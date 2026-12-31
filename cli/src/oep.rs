//! en: Commands on an OEP probe (docs/oep-host.ja.md §4-§6): recognising one from `--probe`,
//! opening a session with the lock rules of ArduinoCore-CH32RV oep-workflow §4.3, attaching, and
//! `flash` through ch32rv's RAM loader. The target is identified from the chip id the probe reads
//! at attach (WCH DMI 0x7F), never from a WCH family byte.
//! ja: OEP の probe でのコマンド。`--probe` から見分け、oep-workflow §4.3 の lock の規則で session を
//! 開き、attach して、ch32rv の RAM loader で `flash` する。target は attach で読む chip id から引く。

use std::process::ExitCode;
use std::time::{Duration, Instant};

use ch32rv_contract::{ErrorKind, ResultEnvelope};
use ch32rv_dmi::{ResetMode, TargetAccess};
use ch32rv_oep::address::{Address, Via};
use ch32rv_oep::registry::core as oep_core;
use ch32rv_oep::session::{OepError, Probe, random_session_id};
use ch32rv_oep::target::{AttachOptions, OepDtm, WireKind, attach, detach};
use ch32rv_usb::Selector;

use crate::args::{Cli, FlashArgs};
use crate::cmd_probe::fail;
use crate::parse;

/// Where an OEP probe is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OepAddr {
    /// en: A serial port given as it is, with no unit named (a tool convenience): COBS on that
    /// port, or the transports of the OEP device that owns it. ja: そのまま渡した serial port
    /// (unit を名指さない、道具の便利機能)。
    Serial(String),
    /// `oep://<probe>[/<port>[/<target>]][?via=<route>]` (host guide §5.3): the place, and the
    /// route it was resolved to.
    Named { place: AddrPlace, route: Route },
    /// A WCH-Link, reached through its broker (which maps OEP onto the Link).
    Wch(crate::broker::BrokerTarget),
}

/// en: The place an `oep://` address names: the probe's unit id, the port named by its labels'
/// `S`, and the target by its individual name (`<family>-<unique id hex>`, checked on the
/// connection before any side effect). ja: アドレスの場所(probe、口、target)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AddrPlace {
    pub(crate) unit: String,
    pub(crate) port: Option<String>,
    pub(crate) target: Option<String>,
}

/// en: How an `oep://` address reaches its probe. Every route checks, once open, that confirm /
/// describe answer the unit id the address names (host guide §5.3). ja: アドレスの probe への
/// 経路。どの経路も、開いたら unit id が名指したものかを確かめる。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Route {
    /// On USB (no `via`, or `via=usb|bulk|hid|cdc`): the device's serial port (which finds the
    /// device) and the `via` given.
    Usb { path: String, via: Option<Via> },
    /// `via=tty:<path>`: that OS serial port.
    Tty(String),
    /// TCP: the endpoint DNS-SD announced (no `via` and not on USB, or `via=net`), or the one
    /// `via=tcp:<host>:<port>` names; `via` as given.
    Net { addr: String, via: Option<Via> },
    /// `via=tcp:127.0.0.1:<port>` naming a ch32rv broker on this host: opened directly (a broker
    /// is never put in front of a broker).
    Broker(String),
}

impl OepAddr {
    /// The place, when an `oep://` address named one.
    pub(crate) fn place(&self) -> Option<&AddrPlace> {
        match self {
            OepAddr::Named { place, .. } => Some(place),
            _ => None,
        }
    }

    /// The port the address names (`oep://<probe>/<port>`), if it does.
    pub(crate) fn port(&self) -> Option<&str> {
        self.place().and_then(|p| p.port.as_deref())
    }

    /// The target the address names (`oep://<probe>/<port>/<target>`), if it does.
    pub(crate) fn target(&self) -> Option<&str> {
        self.place().and_then(|p| p.target.as_deref())
    }

    /// en: Reached on a serial port as such (a bare path, or `via=tty:`): its lock may be taken
    /// at once when that port is the probe's only transport (oep-workflow §4.3).
    /// ja: serial port そのもので届く(path か `via=tty:`)。
    pub(crate) fn raw_serial(&self) -> bool {
        matches!(
            self,
            OepAddr::Serial(_)
                | OepAddr::Named {
                    route: Route::Tty(_),
                    ..
                }
        )
    }

    /// en: The broker that serves this address (`None`: the address is a ch32rv broker itself,
    /// opened directly). Every OEP probe is used through its broker, whatever the route (the
    /// user's decision, 2026-10-07: the same behaviour everywhere).
    /// ja: このアドレスを受け持つブローカー。ブローカー自身のアドレスなら None(直接つなぐ)。
    pub(crate) fn broker_target(&self) -> Option<crate::broker::BrokerTarget> {
        use crate::broker::BrokerTarget;
        match self {
            OepAddr::Serial(p) => Some(BrokerTarget::Serial(p.clone())),
            OepAddr::Named { place, route } => match route {
                Route::Usb { path, via } => Some(BrokerTarget::Oep {
                    unit: place.unit.clone(),
                    path: path.clone(),
                    via: via.clone(),
                }),
                Route::Tty(path) => Some(BrokerTarget::Oep {
                    unit: place.unit.clone(),
                    path: path.clone(),
                    via: Some(Via::Tty(path.clone())),
                }),
                Route::Net { addr, via } => Some(BrokerTarget::Net {
                    addr: addr.clone(),
                    unit: place.unit.clone(),
                    via: via.clone(),
                }),
                Route::Broker(_) => None,
            },
            OepAddr::Wch(t) => Some(t.clone()),
        }
    }
}

/// How long a lookup by unit id browses DNS-SD (a probe answers its query at once; this covers a
/// slow Wi-Fi).
const BROWSE_WAIT: Duration = Duration::from_millis(1500);

/// en: The unit id the probe at `addr` describes, from a short direct look (connect, confirm,
/// describe; a few seconds at most). `None` when it cannot be reached or does not say.
/// ja: `addr` の probe が describe で言う unit id(短く直接つないで読む)。届かなければ None。
pub(crate) fn unit_at(addr: &str) -> Option<String> {
    // en: Known already, and its broker runs: that broker holds one of the probe's connections,
    // and a probe serves only a few (the reference probe and the virtual bench 3), so it is not
    // asked again.
    // ja: 既に分かっていてそのブローカーが動いていれば聞き直さない(probe は同時接続が限られる)。
    let memo = unit_memo(addr);
    if let Some(u) = std::fs::read_to_string(&memo)
        .ok()
        .and_then(|t| t.lines().next().map(|l| l.trim().to_owned()))
        .filter(|u| !u.is_empty())
    {
        let t = crate::broker::BrokerTarget::Net {
            addr: addr.to_owned(),
            unit: u.clone(),
            via: None,
        };
        if crate::broker::existing_link_for(&t).is_some() {
            return Some(u);
        }
    }
    let (u, firmware, model) = read_identity(addr)?;
    let _ = ch32rv_usb::create_runtime_dir();
    let _ = std::fs::write(
        &memo,
        format!(
            "{u}\n{}\n{}\n",
            firmware.unwrap_or_default(),
            model.unwrap_or_default()
        ),
    );
    Some(u)
}

/// en: Where the unit id, firmware and model (lines 1-3) last read at `addr` are kept.
/// ja: `addr` で最後に読んだ unit id、firmware、model(1〜3 行目)の控え。
fn unit_memo(addr: &str) -> std::path::PathBuf {
    ch32rv_usb::runtime_dir().join(format!(
        "{}.unit",
        ch32rv_usb::sanitize_key(&format!("oep-tcp-{addr}"))
    ))
}

/// en: The firmware the probe at `addr` described when [`unit_at`] last read it.
/// ja: [`unit_at`] が最後に読んだときの firmware。
pub(crate) fn firmware_at(addr: &str) -> Option<String> {
    memo_line(addr, 1)
}

/// en: The model (`esp32`) the probe at `addr` described when [`unit_at`] last read it.
/// ja: [`unit_at`] が最後に読んだときの model。
pub(crate) fn model_at(addr: &str) -> Option<String> {
    memo_line(addr, 2)
}

/// en: An OEP probe on the network named as the USB ones are (`OEP probe (esp32)`).
/// ja: ネットワークの OEP の probe の名前(USB のものと同じ形)。
pub(crate) fn net_model(addr: &str) -> String {
    model_at(addr).map_or_else(|| "OEP probe".to_owned(), |m| format!("OEP probe ({m})"))
}

fn memo_line(addr: &str, n: usize) -> Option<String> {
    std::fs::read_to_string(unit_memo(addr))
        .ok()?
        .lines()
        .nth(n)
        .map(|l| l.trim().to_owned())
        .filter(|f| !f.is_empty())
}

/// The unit id, firmware and model fn 0's describe gives, read directly over TCP.
fn read_identity(addr: &str) -> Option<(String, Option<String>, Option<String>)> {
    use std::net::ToSocketAddrs;
    let sa = addr.to_socket_addrs().ok()?.next()?;
    let s = std::net::TcpStream::connect_timeout(&sa, Duration::from_secs(2)).ok()?;
    let _ = s.set_nodelay(true);
    let mut link = ch32rv_oep::link::Link::new(Box::new(s), ch32rv_oep::link::Framing::Length);
    link.set_timeout(Duration::from_secs(2));
    let mut p = Probe::connect(link).ok()?;
    let d = p.describe(ch32rv_oep::registry::core::FN).ok()?;
    let text = |tag: u8| {
        d.iter()
            .find(|t| t.tag == tag)
            .map(|t| String::from_utf8_lossy(&t.value).into_owned())
    };
    use ch32rv_oep::registry::core::tlvs::describe as dt;
    Some((
        text(dt::UNIT_ID)?.to_ascii_lowercase(),
        text(dt::FIRMWARE),
        text(dt::MODEL),
    ))
}

/// en: A probe found by DNS-SD, opened over TCP: used only when describe's unit_id is the one
/// named (transports §3; the TXT record is only a pointer). ja: DNS-SD で見つけた probe を TCP で開く。
/// describe の unit_id が名指したものと同じときだけ使う。
pub(crate) fn open_net(addr: &str, unit: &str) -> Result<Probe, String> {
    let link = ch32rv_oep::link::open_tcp(addr).map_err(|e| format!("{addr}: {e}"))?;
    let mut p = Probe::connect(link).map_err(|e| format!("{addr}: {e}"))?;
    verify_unit(&mut p, unit).map_err(|e| format!("{addr}: {e}"))?;
    Ok(p)
}

/// en: Whether the probe just opened (confirmed) is the unit an address named: fn 0 describe's
/// unit_id, case aside (oep-transports §3). Every route checks this before the probe is used (host
/// guide §5.3: a route never makes another probe acceptable). ja: 開いた probe が名指した unit か
/// (fn 0 describe の unit_id、大小は区別しない)。どの経路でも使う前に確かめる。
pub(crate) fn verify_unit(p: &mut Probe, unit: &str) -> Result<(), String> {
    let said = p
        .describe(oep_core::FN)
        .ok()
        .and_then(|t| {
            t.into_iter()
                .find(|t| t.tag == oep_core::tlvs::describe::UNIT_ID)
        })
        .map(|t| String::from_utf8_lossy(&t.value).into_owned());
    match said {
        Some(u) if u.eq_ignore_ascii_case(unit) => Ok(()),
        Some(u) => Err(format!("the probe there is unit {u}, not {unit}: not used")),
        None => Err(format!(
            "the probe there does not say its unit_id (wanted {unit}): not used"
        )),
    }
}

/// en: The one place that decides what an OEP probe is (oep-transports §3): a USB device with the
/// project's VID:PID (1209:4F45, registry `usb`), read without opening it. Any other device is
/// used only when the user names it (`oep://<unit_id>`, compared with its serial) or picks its
/// port. iProduct is display text and never decides it.
/// ja: OEP の probe の判定はここだけ。プロジェクトの VID:PID(1209:4F45)の device。iProduct では
/// 判定しない。ほかの device は利用者が名指すか口を選んだときだけ使う。
pub(crate) fn is_oep_device(dev: &ch32rv_usb::UsbDeviceInfo) -> bool {
    use ch32rv_oep::registry::usb;
    dev.vid() == usb::PROJECT_VID && dev.pid() == usb::PROJECT_PID
}

/// The OEP probes on USB.
pub(crate) fn oep_devices() -> Vec<ch32rv_usb::UsbDeviceInfo> {
    ch32rv_usb::enumerate()
        .unwrap_or_default()
        .into_iter()
        .filter(is_oep_device)
        .collect()
}

/// en: An OEP probe on USB, read lock-free and quickly for a listing - through its broker's link
/// when one runs (never started here), else on its serial port opened briefly. None when it
/// cannot be read within short waits (another tool holds the port, older firmware).
/// ja: 一覧用に OEP の probe を lock 無しで短く読む(ブローカーがあればその link、無ければ serial
/// port を短く開く)。読めなければ None。
pub(crate) fn probe_for_listing(dev: &ch32rv_usb::UsbDeviceInfo) -> Option<Probe> {
    let quick = Duration::from_millis(300);
    // en: A probe without a CDC (a CH32 OEP firmware's default is vendor bulk + HID only) is
    // read on those, found by the device itself.
    // ja: CDC の無い probe(CH32 の OEP の firmware の既定は vendor bulk と HID だけ)は、device
    // そのものからそれらで読む。
    let port = oep_port(dev);
    let broker = match &port {
        Some(path) => crate::broker::existing_link(path),
        None => crate::broker::existing_link_for(&crate::broker::BrokerTarget::Oep {
            unit: probe_id(dev),
            path: usb_place(dev),
            via: None,
        }),
    };
    match broker {
        Some(mut l) => {
            l.set_timeout(quick);
            Probe::connect(l).ok()
        }
        None => connect_device(dev, true, true, true, Some(quick), &mut None)
            .or_else(|| connect_serial(&port?, Some(quick)).ok())
            .map(|(p, _)| p),
    }
}

/// en: The firmware text fn 0's describe gives (`0.0.36+12e1222`), read as [`probe_for_listing`].
/// ja: fn 0 の describe の firmware(一覧用に短く読む)。
pub(crate) fn firmware_for_listing(dev: &ch32rv_usb::UsbDeviceInfo) -> Option<String> {
    let mut p = probe_for_listing(dev)?;
    p.describe(oep_core::FN)
        .ok()?
        .into_iter()
        .find(|t| t.tag == oep_core::tlvs::describe::FIRMWARE)
        .map(|t| String::from_utf8_lossy(&t.value).into_owned())
}

/// A probe's name in `oep://<probe>/…`: its USB serial number, else its USB position.
pub(crate) fn probe_id(dev: &ch32rv_usb::UsbDeviceInfo) -> String {
    dev.serial()
        .map(str::to_owned)
        .unwrap_or_else(|| dev.topology())
}

/// The serial port that carries OEP: every CDC interface of an OEP probe takes OEP (oep-transports §3),
/// so the first.
pub(crate) fn oep_port(dev: &ch32rv_usb::UsbDeviceInfo) -> Option<String> {
    dev.serial_ports().into_iter().next()
}

/// en: The probe opened on some port is also on USB as an OEP device that discovery lists (its
/// ports are the IDE's ports): its describe unit_id is the serial number of one of
/// [`oep_devices`] (oep-transports §3 / oep-core §7.5, compared case aside). `discoverable` cannot tell this
/// until the project's VID:PID exists (oep-spec 2108125).
/// ja: どこかの口で開いた probe が、discovery の一覧に出る USB の OEP の device でもあるか(describe の
/// unit_id が USB の serial と同じか、大小は区別しない)。
fn listed_on_usb(p: &mut Probe) -> bool {
    let Ok(tlvs) = p.describe(oep_core::FN) else {
        return false;
    };
    let Some(unit) = tlvs
        .iter()
        .find(|t| t.tag == oep_core::tlvs::describe::UNIT_ID)
        .map(|t| String::from_utf8_lossy(&t.value).into_owned())
    else {
        return false;
    };
    let serials: Vec<String> = oep_devices()
        .iter()
        .filter_map(|d| d.serial().map(str::to_owned))
        .collect();
    unit_among(&unit, &serials)
}

/// Whether `unit_id` is one of `serials`, case aside (oep-transports §3).
fn unit_among(unit_id: &str, serials: &[String]) -> bool {
    !unit_id.is_empty() && serials.iter().any(|s| s.eq_ignore_ascii_case(unit_id))
}

/// Whether the serial port `path` belongs to an OEP probe (as [`is_oep_device`] decides).
fn port_of_oep_device(path: &str) -> bool {
    let at_topology = path.strip_prefix(TOPOLOGY);
    let sel = match at_topology {
        Some(t) => Selector::Topology(t.to_owned()),
        None => Selector::Port(path.to_owned()),
    };
    oep_devices()
        .iter()
        .enumerate()
        .any(|(i, d)| sel.matches(d, i))
}

/// An OEP vendor bulk pair as a link's byte stream (`length(u16)` framing, oep-transports §1).
struct VendorBulk(ch32rv_usb::BulkPipe);

impl ch32rv_oep::link::ByteStream for VendorBulk {
    fn write_all(&mut self, data: &[u8]) -> std::io::Result<()> {
        self.0
            .write(data, Duration::from_secs(1))
            .map_err(std::io::Error::other)
    }

    fn read_timeout(&mut self, buf: &mut [u8], timeout: Duration) -> std::io::Result<usize> {
        self.0.read(buf, timeout).map_err(std::io::Error::other)
    }
}

#[cfg(target_os = "linux")]
type HidPipe = ch32rv_usb::hidraw::HidFile;
#[cfg(not(target_os = "linux"))]
type HidPipe = hidapi::HidDevice;

/// An OEP HID interface as a link's byte stream: the length-framed stream packed into its vendor
/// reports (oep-transports §1).
struct OepHid {
    dev: HidPipe,
    shape: ch32rv_oep::hid::ReportShape,
    writer: ch32rv_oep::hid::HidWriter,
    reader: ch32rv_oep::hid::HidReader,
    /// Whole frames' bytes the reader gave, for the link to read.
    rx: std::collections::VecDeque<u8>,
}

impl OepHid {
    /// The vendor HID interface of the OEP device `dev`, if it has one that opens.
    #[cfg(target_os = "linux")]
    fn open(dev: &ch32rv_usb::UsbDeviceInfo) -> Option<OepHid> {
        use ch32rv_oep::registry::usb;
        // From the device's own sysfs, not hidapi's list of every HID device.
        ch32rv_usb::hidraw::nodes_at(&dev.topology())
            .into_iter()
            .filter(|n| {
                n.usages()
                    .contains(&(usb::HID_USAGE_PAGE, u16::from(usb::HID_USAGE)))
            })
            .find_map(|n| {
                let h = ch32rv_usb::hidraw::HidFile::open(&n.path).ok()?;
                Some(Self::with(
                    h,
                    ch32rv_oep::hid::vendor_report(&n.descriptor)?,
                ))
            })
    }

    fn with(dev: HidPipe, shape: ch32rv_oep::hid::ReportShape) -> OepHid {
        OepHid {
            dev,
            shape,
            writer: ch32rv_oep::hid::HidWriter::new(shape),
            reader: ch32rv_oep::hid::HidReader::new(shape),
            rx: std::collections::VecDeque::new(),
        }
    }

    /// The vendor HID interface of the OEP device `dev`, if it has one that opens.
    #[cfg(not(target_os = "linux"))]
    fn open(dev: &ch32rv_usb::UsbDeviceInfo) -> Option<OepHid> {
        let api = ch32rv_boot::hid_api().ok()?;
        for info in api.device_list() {
            if info.vendor_id() != dev.vid()
                || info.product_id() != dev.pid()
                || info.serial_number() != dev.serial()
                || info.usage_page() != ch32rv_oep::registry::usb::HID_USAGE_PAGE
                || info.usage() != u16::from(ch32rv_oep::registry::usb::HID_USAGE)
            {
                continue;
            }
            let Ok(h) = info.open_device(&api) else {
                continue;
            };
            let mut desc = [0u8; 4096];
            let Ok(n) = h.get_report_descriptor(&mut desc) else {
                continue;
            };
            if let Some(shape) = ch32rv_oep::hid::vendor_report(&desc[..n]) {
                return Some(Self::with(h, shape));
            }
        }
        None
    }
}

impl ch32rv_oep::link::ByteStream for OepHid {
    fn write_all(&mut self, data: &[u8]) -> std::io::Result<()> {
        for r in self.writer.pack(data) {
            self.dev.write(&r).map_err(std::io::Error::other)?;
        }
        Ok(())
    }

    fn read_timeout(&mut self, buf: &mut [u8], timeout: Duration) -> std::io::Result<usize> {
        if self.rx.is_empty() {
            let mut r = vec![0u8; 1 + self.shape.input];
            #[cfg(target_os = "linux")]
            let wait = timeout.max(Duration::from_millis(1));
            #[cfg(not(target_os = "linux"))]
            let wait = i32::try_from(timeout.as_millis().max(1)).unwrap_or(i32::MAX);
            let n = self
                .dev
                .read_timeout(&mut r, wait)
                .map_err(std::io::Error::other)?;
            for frame in self.reader.push(&r[..n]) {
                self.rx.extend(frame);
            }
        }
        let n = buf.len().min(self.rx.len());
        for (d, s) in buf.iter_mut().zip(self.rx.drain(..n)) {
            *d = s;
        }
        Ok(n)
    }
}

/// en: Connect (confirm) to the probe behind the serial port `path` by the transports in the order
/// oep-transports §3 gives: the vendor bulk pair of the OEP device that owns the port, its vendor HID,
/// then the port itself. `via` keeps to the route an address picked (`bulk`, `hid`, `cdc` /
/// `tty:` the port itself; none or `usb` any). `timeout` shortens each reply wait (discovery).
/// Returns the probe, the transport's name, and why the vendor bulk pair was not it when it was tried.
/// ja: serial port `path` の裏の probe に、§3.3 の順(その port を持つ OEP の device の vendor bulk、
/// vendor の HID、port そのもの)でつなぐ(confirm まで)。`via` はアドレスが選んだ経路だけを使う。
pub(crate) fn connect_upstream(
    path: &str,
    via: Option<&Via>,
    timeout: Option<Duration>,
) -> Result<(Probe, &'static str, Option<String>), String> {
    let mut no_bulk = None;
    let (bulk, hid, serial) = match via {
        None | Some(Via::Usb) => (true, true, true),
        Some(Via::Bulk) => (true, false, false),
        Some(Via::Hid) => (false, true, false),
        Some(_) => (false, false, true),
    };
    let at_topology = path.strip_prefix(TOPOLOGY);
    let sel = match at_topology {
        Some(t) => Selector::Topology(t.to_owned()),
        None => Selector::Port(path.to_owned()),
    };
    let dev = (bulk || hid)
        .then(|| {
            oep_devices()
                .into_iter()
                .enumerate()
                .find(|(i, d)| sel.matches(d, *i))
                .map(|(_, d)| d)
        })
        .flatten();
    if let Some(d) = &dev
        && let Some((p, t)) = connect_device(d, bulk, hid, false, timeout, &mut no_bulk)
    {
        return Ok((p, t, no_bulk));
    }
    if at_topology.is_some() {
        return Err(format!(
            "the OEP device at USB {path} did not answer on its vendor HID / bulk interface (it has no serial port)"
        ));
    }
    if !serial {
        let what = if bulk { "vendor bulk" } else { "vendor HID" };
        let why = no_bulk.map(|e| format!(" ({e})")).unwrap_or_default();
        return Err(format!(
            "the OEP device behind {path} did not answer on its {what} interface{why}"
        ));
    }
    connect_serial(path, timeout).map(|(p, t)| (p, t, no_bulk))
}

/// The probe behind the serial port `path`, on the port itself.
fn connect_serial(path: &str, timeout: Option<Duration>) -> Result<(Probe, &'static str), String> {
    let mut link = ch32rv_oep::link::open_serial(path).map_err(|e| match &e {
        ch32rv_oep::link::LinkError::Io(io)
            if io.kind() == std::io::ErrorKind::PermissionDenied =>
        {
            format!("{e}: {}", crate::session::access_denied_fix())
        }
        _ => e.to_string(),
    })?;
    if let Some(t) = timeout {
        link.set_timeout(t);
    }
    Probe::connect(link)
        .map(|p| (p, "serial"))
        .map_err(|e| e.to_string())
}

/// en: What stands in a route's `path` for a probe without a serial port: `topology:<bus>-<ports>`,
/// the USB position it is found by. ja: serial port の無い probe の route の `path`(USB の位置)。
const TOPOLOGY: &str = "topology:";

/// The route `path` of a probe without a serial port ([`TOPOLOGY`]).
fn usb_place(dev: &ch32rv_usb::UsbDeviceInfo) -> String {
    format!("{TOPOLOGY}{}", dev.topology())
}

/// en: Connect to an OEP device on its vendor HID and / or vendor bulk interface (HID first when
/// `hid_first`), without its serial port. HID first is for discovery's lock-free
/// reads (oep-workflow §3.3): no other tool holds it, it does not contend with a monitor for the
/// serial port (TIOCEXCL) and leaves no DTR on a bound CDC. The transport it answered on comes back with it.
/// ja: OEP の device に vendor HID / vendor bulk でつなぐ(`hid_first` なら HID が先)。serial port は
/// 使わない。答えた transport も返す。
///
/// en: A bulk interface in use is waited for (not with `hid_first`): another program's look at the
/// probe lasts a moment, while the route chosen here lasts as long as the broker - on macOS a debug
/// session went over HID, five times slower, for a listing that ran as it began (2026-12-29).
/// `no_bulk`: why bulk was not it.
/// ja: 使用中の bulk は少し待つ(`hid_first` でなければ)。ほかのプログラムが一覧のために読むのは一瞬だが、
/// ここで決めた経路はブローカーが終わるまで続く。`no_bulk` は bulk を使わなかった理由。
fn connect_device(
    d: &ch32rv_usb::UsbDeviceInfo,
    bulk: bool,
    hid: bool,
    hid_first: bool,
    timeout: Option<Duration>,
    no_bulk: &mut Option<String>,
) -> Option<(Probe, &'static str)> {
    /// Longer than a listing holds a probe.
    const BUSY_WAIT: Duration = Duration::from_secs(3);
    let try_link = |stream: Box<dyn ch32rv_oep::link::ByteStream>, self_synced: bool| {
        let mut link = ch32rv_oep::link::Link::new(stream, ch32rv_oep::link::Framing::Length);
        if self_synced {
            link.set_self_synced();
        }
        if let Some(t) = timeout {
            link.set_timeout(t);
        }
        Probe::connect(link).ok()
    };
    if hid_first
        && hid
        && let Some(p) = OepHid::open(d).and_then(|h| try_link(Box::new(h), true))
    {
        return Some((p, "hid"));
    }
    if bulk {
        let since = std::time::Instant::now();
        let opened = loop {
            // class 0xFF, subclass 'O', protocol 'E' (oep-transports §3)
            match d.open_vendor_bulk(
                ch32rv_oep::registry::usb::VENDOR_BULK_SUBCLASS,
                ch32rv_oep::registry::usb::VENDOR_BULK_PROTOCOL,
            ) {
                Err(ch32rv_usb::UsbError::Busy(_)) if !hid_first && since.elapsed() < BUSY_WAIT => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                r => break r,
            }
        };
        match opened {
            Ok(Some(pipe)) => match try_link(Box::new(VendorBulk(pipe)), false) {
                Some(p) => return Some((p, "vendor-bulk")),
                None => *no_bulk = Some("no answer on it".to_owned()),
            },
            // A probe without one: its other routes are what it has.
            Ok(None) => {}
            Err(e) => *no_bulk = Some(e.to_string()),
        }
    }
    if !hid_first
        && hid
        && let Some(p) = OepHid::open(d).and_then(|h| try_link(Box::new(h), true))
    {
        return Some((p, "hid"));
    }
    None
}

/// en: Resolve an `oep://` address (host guide §5.3) to its route. The probe segment is looked up
/// by unit id - on USB against the serial (case aside, transports §3), on the network by DNS-SD's
/// TXT - and nothing else stands in when it is not found. Without `via`: USB, else DNS-SD.
/// ja: `oep://` のアドレスを経路まで解く。probe の段は unit id で引き(USB は serial、ネットワークは
/// DNS-SD の TXT)、見つからなければ止める。`via` が無ければ USB、無ければ DNS-SD。
pub(crate) fn resolve_oep(a: &Address) -> Result<OepAddr, String> {
    let id = a.probe.as_str();
    let place = AddrPlace {
        unit: id.to_owned(),
        port: a.port.clone(),
        target: a.target.clone(),
    };
    let on_usb = || {
        oep_devices()
            .into_iter()
            .find(|d| probe_id(d).eq_ignore_ascii_case(id))
    };
    // en: A probe without a CDC (a CH32 OEP firmware's default: vendor bulk + HID only) is found
    // by its USB position instead of its serial port; only `via=cdc` needs the port.
    // ja: CDC の無い probe(CH32 の OEP の firmware の既定は vendor bulk と HID だけ)は、serial port
    // の代わりに USB の位置で探す。serial port が要るのは `via=cdc` だけ。
    let usb = |dev: ch32rv_usb::UsbDeviceInfo, via: Option<Via>| match oep_port(&dev) {
        Some(path) => Ok(Route::Usb { path, via }),
        None if matches!(via, Some(Via::Cdc)) => Err(format!("OEP probe {id} has no serial port")),
        None => Ok(Route::Usb {
            path: usb_place(&dev),
            via,
        }),
    };
    let route = match &a.via {
        None => match on_usb() {
            Some(dev) => usb(dev, None)?,
            None => by_dns_sd(id, None)?,
        },
        Some(v @ (Via::Usb | Via::Bulk | Via::Hid | Via::Cdc)) => match on_usb() {
            Some(dev) => usb(dev, Some(v.clone()))?,
            None => return Err(format!("no OEP probe {id} is connected over USB (via={v})")),
        },
        Some(Via::Net) => by_dns_sd(id, Some(Via::Net))?,
        Some(Via::Tcp(t)) if crate::broker::is_broker_endpoint(t) => Route::Broker(t.clone()),
        Some(v @ Via::Tcp(t)) => Route::Net {
            addr: t.clone(),
            via: Some(v.clone()),
        },
        Some(Via::Tty(p)) => Route::Tty(p.clone()),
    };
    Ok(OepAddr::Named { place, route })
}

/// en: Parse and resolve an `oep://` address (the IDE monitor's OPEN, which reports a string).
/// ja: `oep://` のアドレスをパースして解く(IDE の monitor の OPEN 用)。
pub(crate) fn resolve_oep_url(url: &str) -> Result<OepAddr, String> {
    resolve_oep(&Address::parse(url)?)
}

/// A probe announcing unit id `id` on the local network (DNS-SD `_oep._tcp`).
fn by_dns_sd(id: &str, via: Option<Via>) -> Result<Route, String> {
    let f = crate::mdns::find_unit(id, BROWSE_WAIT).ok_or_else(|| {
        let usb = if via.is_none() {
            "connected over USB or "
        } else {
            ""
        };
        format!(
            "no OEP probe {id} is {usb}announced on the local network \
             (mDNS: name it oep://{id}?via=tcp:<host>:<port> where mDNS does not reach)"
        )
    })?;
    let addr = f
        .endpoint()
        .ok_or_else(|| format!("OEP probe {id} announces no reachable endpoint"))?;
    Ok(Route::Net { addr, via })
}

/// en: Whether `--probe` names an OEP probe: an `oep://` address, or a serial port that no
/// WCH-Link owns. `None` leaves the command on the WCH-Link path.
/// ja: `--probe` が OEP の probe を指すか(`oep://…`、WCH-Link のものでない serial port)。
pub(crate) fn addr(cli: &Cli, cmd: &str) -> Result<Option<OepAddr>, ExitCode> {
    match crate::cmd_probe::parse_selector(cli, cmd)? {
        Some(Selector::Port(p)) if p.starts_with("oep://") => {
            let a = Address::parse(&p)
                .map_err(|m| fail(cli, cmd, ErrorKind::Usage, format!("--probe: {m}"), None))?;
            resolve_oep(&a)
                .map(Some)
                .map_err(|m| fail(cli, cmd, ErrorKind::DeviceNotFound, m, None))
        }
        Some(Selector::Port(p)) if !p.starts_with("wchlink://") => {
            let sel = Selector::Port(p.clone());
            let owned = crate::cmd_probe::wch_devices()
                .unwrap_or_default()
                .iter()
                .enumerate()
                .any(|(i, e)| sel.matches(&e.dev, i));
            if owned {
                return Ok(running_wch_broker(cli, cmd));
            }
            Ok(Some(OepAddr::Serial(p)))
        }
        _ => Ok(running_wch_broker(cli, cmd)),
    }
}

/// en: Whether the command goes to an OEP probe (not a WCH-Link, directly or through its broker).
/// ja: コマンドが OEP の probe へ行くか(WCH-Link でない。直接でもブローカー経由でも)。
pub(crate) fn oep_route(cli: &Cli, cmd: &str) -> Result<bool, ExitCode> {
    addr(cli, cmd).map(|a| a.is_some_and(|a| !matches!(a, OepAddr::Wch(_))))
}

/// en: `--lock-timeout` (seconds): how long a session waits for a probe another host holds, and a
/// broker for the probe's lock. Set from the command line in `main`.
/// ja: `--lock-timeout`(秒)。他の host が持つ probe を session が待つ時間、ブローカーが probe の
/// lock を待つ時間。`main` がコマンドラインから入れる。
pub(crate) static LOCK_WAIT_S: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(10);
/// en: `--timeout` (seconds, 0: the link's default): how long one transfer to the probe may take.
/// ja: `--timeout`(秒、0 は link の既定)。probe との転送 1 回の上限。
pub(crate) static LINK_TIMEOUT_S: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

pub(crate) fn lock_wait() -> Duration {
    Duration::from_secs(LOCK_WAIT_S.load(std::sync::atomic::Ordering::Relaxed))
}

/// `--timeout` on `link`, when it was given.
pub(crate) fn apply_timeout(link: &mut ch32rv_oep::link::Link) {
    match LINK_TIMEOUT_S.load(std::sync::atomic::Ordering::Relaxed) {
        0 => {}
        s => link.set_timeout(Duration::from_secs(s)),
    }
}

/// Whether this process has borrowed the WCH-Link from its broker for the command it runs.
static LINK_BORROWED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// en: The Link is borrowed for the rest of the command (`main`): it opens the Link itself.
/// ja: Link を借りた(`main`)。コマンドの終わりまで、Link は自分で直接開く。
pub(crate) fn link_borrowed() {
    LINK_BORROWED.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// en: The WCH-Link `--probe` names, when its broker is running (a monitor or another client holds
/// the Link through it): the command then goes through the broker too, since the broker holds the
/// Link. Otherwise None, and the command opens the Link directly as always.
/// ja: `--probe` の WCH-Link のブローカーが動いていれば(monitor などが Link をブローカー経由で持って
/// いる)、コマンドもブローカーを通す(Link はブローカーが持っている)。動いていなければ None で、今まで
/// どおり直接開く。
///
/// Also None once this command has borrowed the Link ([`link_borrowed`]): the broker has let go of
/// it, and going through the broker would wait for the target hold this command already has.
/// このコマンドが Link を借りた後も None: ブローカーは手放しているし、通すと自分の持つ hold を自分で待つ。
pub(crate) fn running_wch_broker(cli: &Cli, cmd: &str) -> Option<OepAddr> {
    if LINK_BORROWED.load(std::sync::atomic::Ordering::Relaxed) {
        return None;
    }
    let sel = crate::cmd_probe::parse_selector(cli, cmd).ok()?;
    let entries = crate::cmd_probe::wch_devices().ok()?;
    let i = ch32rv_usb::resolve(sel.as_ref(), entries.iter().map(|e| &e.dev)).ok()?;
    let t = crate::broker::BrokerTarget::wch(&entries[i]);
    if crate::broker::broker_runs(&t) {
        return Some(OepAddr::Wch(t));
    }
    // `monitor --source uart` (the default) uses the Link's CDC only.
    let cdc_only = matches!(
        &cli.command,
        crate::args::Command::Monitor(m) if m.cmd.is_none()
            && matches!(m.source, None | Some(ch32rv_contract::policy::MonitorSource::Uart))
    );
    if !cdc_only {
        ask_for_link(&entries[i]);
    }
    None
}

/// The request [`ask_for_link`] keeps up.
static LINK_ASKED: std::sync::Mutex<Option<ch32rv_usb::Want>> = std::sync::Mutex::new(None);

/// en: This command opens the WCH-Link itself: an `auto` monitor on it lets go of it, and stays
/// away until the command ends (or [`link_no_longer_asked`]). Waits a moment for that, since some
/// commands open the Link without waiting for its lock (`probe info`, `recover`).
/// ja: このコマンドは WCH-Link を自分で開く。`auto` の monitor に手放してもらい、コマンドが終わるまで
/// 戻らないでもらう。lock を待たずに開くコマンドのために、手放すのを少し待つ。
fn ask_for_link(entry: &crate::cmd_probe::Entry) {
    let key = entry.lock_key();
    let Some(want) = ch32rv_usb::DeviceLock::want(&key) else {
        return;
    };
    if let Ok(mut g) = LINK_ASKED.lock() {
        *g = Some(want);
    }
    let _ = ch32rv_usb::DeviceLock::acquire(&key, lock_wait().min(Duration::from_millis(1500)));
}

/// An `auto` monitor starts in this process: it would see the command's own request.
pub(crate) fn link_no_longer_asked() {
    if let Ok(mut g) = LINK_ASKED.lock() {
        *g = None;
    }
}

fn oep_fail(cli: &Cli, cmd: &str, e: OepError) -> ExitCode {
    let (kind, hint) = match &e {
        OepError::Locked { .. } => (
            ErrorKind::DeviceBusy,
            Some(
                "another program or command is using the probe; wait for it to finish, or give a longer --lock-timeout",
            ),
        ),
        OepError::Link(ch32rv_oep::link::LinkError::NotOep(_)) => (
            ErrorKind::DeviceNotFound,
            Some("this port does not answer OEP v1 (not an OEP probe, or its firmware is too old)"),
        ),
        OepError::Link(ch32rv_oep::link::LinkError::Timeout(_)) => (
            ErrorKind::TransferFailed,
            Some(
                "check that the probe is still connected (USB cable, network); a slow operation can be given longer with --timeout",
            ),
        ),
        OepError::Link(ch32rv_oep::link::LinkError::Io(_)) => (
            ErrorKind::TransferFailed,
            Some("check that the probe is still connected (USB cable, network)"),
        ),
        OepError::Link(_) => (ErrorKind::TransferFailed, None),
        OepError::NoInterface(_) => (
            ErrorKind::CapabilityUnsupported,
            Some(
                "this probe (or its firmware) does not offer it; `ch32rv probe info --probe <address>` lists what it does",
            ),
        ),
        OepError::PinsNeeded { .. } => (ErrorKind::Usage, None),
        OepError::SessionEnded => (
            ErrorKind::TransferFailed,
            Some("run the command again; if it keeps happening, another host is taking the probe"),
        ),
        OepError::Rejected { reason, .. }
            if [
                ch32rv_oep::registry::reject_reasons::UNKNOWN_FUNCTION,
                ch32rv_oep::registry::reject_reasons::UNKNOWN_OPERATION,
                ch32rv_oep::registry::reject_reasons::UNSUPPORTED,
            ]
            .contains(reason) =>
        {
            (
                ErrorKind::TransferFailed,
                Some("the probe's firmware may not offer this; check for a newer firmware"),
            )
        }
        _ => (ErrorKind::TransferFailed, None),
    };
    fail(cli, cmd, kind, e.to_string(), hint)
}

/// en: What a failed attach says: a completed failed answer (`outcome`) is the target not
/// answering on its debug line, said as that (the probe's words kept after it); anything else
/// as the error says it.
/// ja: attach の失敗の文。完了した失敗(outcome)は target が debug の線で答えなかったもの。
fn attach_text(e: &OepError) -> String {
    match e {
        OepError::Failed { outcome, .. } => {
            format!("the target did not answer the probe (outcome 0x{outcome:02x})")
        }
        e => e.to_string(),
    }
}

/// en: What to check when the target did not answer an attach on `wire`, then `next` (what this
/// command can still try), if any. ja: attach に答えなかった target について確かめること。
fn no_answer_hint(wire: WireKind, next: Option<&str>) -> String {
    let lines = match wire {
        WireKind::Swio => "SWIO and GND",
        WireKind::Rvswd => "SWDIO, SWCLK and GND",
    };
    let check = format!("check that the target is powered and that its {lines} reach the probe");
    match next {
        Some(n) => format!("{check}; {n}"),
        None => check,
    }
}

/// en: A failed attach: the target not answering ([`attach_text`]) with what to check, anything
/// else as [`oep_fail`] says it (same exit kinds). ja: attach の失敗(exit の種類は oep_fail と同じ)。
fn attach_fail(cli: &Cli, cmd: &str, e: OepError, wire: WireKind, next: Option<&str>) -> ExitCode {
    if matches!(e, OepError::Failed { .. } | OepError::NotHalted(_)) {
        let hint = no_answer_hint(wire, next);
        return fail(
            cli,
            cmd,
            ErrorKind::TransferFailed,
            attach_text(&e),
            Some(hint.as_str()),
        );
    }
    oep_fail(cli, cmd, e)
}

/// en: What a command that attaches once can still try for firmware that sleeps or takes the
/// debug pins. ja: 寝る / debug のピンを取る firmware に、1 回 attach するコマンドが試せること。
const CATCH_HINT: &str = "firmware that sleeps or takes the debug pins can be caught with --attach-wait 10 (power-cycle or reset the target while it waits) or --connect-under-reset";

/// en: The hint when the port has no NRST line for an attach under reset.
/// ja: attach under reset に NRST の線が無いときの案内。
const NRST_HINT: &str = "wire the target's NRST to a probe pin and label it `<port>.nrst` (`oep settings set <probe> core channel.<pin>.label=<port>.nrst`), or give --pins nrst=<pin>";

/// en: A broker that could not be reached, or whose probe another host kept holding through
/// `--lock-timeout` (exit 13, §3.7). ja: ブローカーに届かない、または `--lock-timeout` の間 probe を
/// 他の host が持ち続けた(exit 13)。
pub(crate) fn broker_fail(cli: &Cli, cmd: &str, e: crate::broker::ClientLinkError) -> ExitCode {
    if e.other_version {
        fail(
            cli,
            cmd,
            ErrorKind::DeviceBusy,
            e.msg,
            Some(OTHER_VERSION_HINT),
        )
    } else if e.busy {
        fail(cli, cmd, ErrorKind::DeviceBusy, e.msg, Some(HELD_HINT))
    } else {
        fail(
            cli,
            cmd,
            ErrorKind::DeviceOpenFailed,
            e.msg,
            Some(
                "the probe's broker could not open the probe or did not start: check that the probe is connected and that no other program has its port open",
            ),
        )
    }
}

/// The hint for a probe another host holds.
const HELD_HINT: &str =
    "another program or command is using the probe; end it or wait for it, or raise --lock-timeout";

/// en: The hint for a broker of another ch32rv. ja: 別の版の ch32rv のブローカーのときの案内。
const OTHER_VERSION_HINT: &str = "another ch32rv (an IDE's bundled one, or one on PATH) uses the probe through its broker; close what it runs (monitor, gdb), or use that ch32rv";

/// en: A `via=tcp:` endpoint that is a broker itself, opened directly: refused (exit 13) when the
/// broker is of another ch32rv. ja: ブローカー自身の `via=tcp:` を直接開く。別の版なら断る(exit 13)。
fn open_broker_directly(t: &str) -> Result<ch32rv_oep::link::Link, (ErrorKind, String)> {
    if let Some(who) = crate::broker::other_broker_at(t) {
        return Err((
            ErrorKind::DeviceBusy,
            format!(
                "{t} is the broker of {who}, not of ch32rv {}",
                env!("CARGO_PKG_VERSION")
            ),
        ));
    }
    ch32rv_oep::link::open_tcp(t).map_err(|e| (ErrorKind::DeviceOpenFailed, e.to_string()))
}

/// en: Connect and confirm, through the probe's broker whatever the route (started if it is not
/// running, docs/oep-host.ja.md §7.2): the broker holds the probe and its session, and this
/// command is one of its clients. Only a `via=tcp:` endpoint that is a ch32rv broker itself is
/// connected to directly. An `oep://` address's unit id is checked on the connection.
/// ja: 接続して confirm。経路によらずブローカー経由(無ければ起動)。この PC のブローカー自身を指す
/// `via=tcp:` だけ直接つなぐ。`oep://` の unit id はつないだ先で確かめる。
fn connect(cli: &Cli, cmd: &str, a: &OepAddr) -> Result<Probe, ExitCode> {
    let mut link = match (a.broker_target(), a) {
        (Some(t), _) => crate::broker::client_link_for(&t).map_err(|e| broker_fail(cli, cmd, e))?,
        (
            None,
            OepAddr::Named {
                route: Route::Broker(t),
                ..
            },
        ) => open_broker_directly(t).map_err(|(kind, m)| {
            let hint = (kind == ErrorKind::DeviceBusy).then_some(OTHER_VERSION_HINT);
            fail(cli, cmd, kind, m, hint)
        })?,
        (None, _) => return Err(fail(cli, cmd, ErrorKind::Usage, "no route", None)),
    };
    apply_timeout(&mut link);
    let mut p = Probe::connect(link).map_err(|e| oep_fail(cli, cmd, e))?;
    // Always a broker here: share its lock with the other tools (oep.probe.share, host guide §7.1).
    p.set_share(true);
    if let Some(place) = a.place() {
        verify_unit(&mut p, &place.unit)
            .map_err(|m| fail(cli, cmd, ErrorKind::DeviceNotFound, m, None))?;
    }
    Ok(p)
}

/// en: The probe's only transport is one serial port (fn 0 describe `transport` lists a single
/// serial kind). Then an exclusive open that succeeded means the previous holder is gone, and its
/// lock may be taken at once (oep-workflow §4.3). A probe that does not say is treated as having
/// several (the safe side).
/// ja: probe の経路が serial 1 本だけか(describe `transport` が serial の種類 1 つ)。そうなら排他で
/// 開けた時点で前の持ち主は居ないので、lock はすぐ奪ってよい。宣言の無い probe は複数とみなす。
pub(crate) fn single_serial(p: &mut Probe) -> bool {
    use ch32rv_oep::registry::core::enums::transport_kind as k;
    let Ok(tlvs) = p.describe(oep_core::FN) else {
        return false;
    };
    // Each transport TLV is index(u8), kind(u8), interface(u8) (oep-core §7.5 0x49): the kind.
    let kinds: Vec<u8> = tlvs
        .iter()
        .filter(|t| t.tag == oep_core::tlvs::describe::TRANSPORT)
        .filter_map(|t| t.value.get(1).copied())
        .collect();
    matches!(kinds.as_slice(), [one] if [k::UART_BRIDGE, k::USB_CDC, k::USB_SERIAL_JTAG].contains(one))
}

/// en: Open a session named `owner` with the oep-workflow §4.3 lock rule: a lock held elsewhere is
/// taken at once on a single-serial probe; otherwise the remaining lease is waited out (up to
/// `--lock-timeout`) and a holder that keeps renewing comes back as `Locked` (with its owner name).
/// ja: `owner` の名で session を開く。serial 1 本の probe ならすぐ奪い、それ以外は残りの lease を
/// 待ち(最長 `--lock-timeout`)、更新し続ける持ち主は `Locked`(owner の名前つき)で返す。
pub(crate) fn open_with_lock_rule(
    p: &mut Probe,
    serial: bool,
    owner: &str,
    lease_ms: u32,
) -> Result<u32, OepError> {
    let sid = random_session_id();
    let deadline = Instant::now() + lock_wait();
    let mut force = false;
    loop {
        match p.open(sid, lease_ms, force, Some(owner)) {
            Ok(_) => return Ok(sid),
            Err(OepError::Locked { .. }) if serial && !force => force = true,
            Err(OepError::Locked { remaining_ms, .. }) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(u64::from(
                    remaining_ms.clamp(50, 1000),
                )));
            }
            Err(e) => return Err(e),
        }
    }
}

fn open_session(cli: &Cli, cmd: &str, p: &mut Probe, serial: bool) -> Result<(), ExitCode> {
    let owner = format!("ch32rv {cmd} pid {}", std::process::id());
    open_with_lock_rule(p, serial, &owner, 3000)
        .map(|_| ())
        .map_err(|e| oep_fail(cli, cmd, e))
}

/// The wire to attach on: the only one the probe has, else SWIO for the one-wire families named
/// by `--chip`, else RVSWD.
fn pick_wire(p: &mut Probe, chip: Option<&str>) -> Result<WireKind, OepError> {
    let has = |p: &mut Probe, k: WireKind| p.interface(k.interface()).is_ok();
    let (rv, sw) = (has(p, WireKind::Rvswd), has(p, WireKind::Swio));
    let one_wire = chip.is_some_and(|c| {
        let u = c.to_ascii_uppercase();
        u.starts_with("CH32V00") || u.starts_with("CH32M007") || u.starts_with("CH641")
    });
    match (rv, sw) {
        (true, false) => Ok(WireKind::Rvswd),
        (false, true) => Ok(WireKind::Swio),
        (true, true) if one_wire => Ok(WireKind::Swio),
        (true, true) => Ok(WireKind::Rvswd),
        (false, false) => Err(OepError::NoInterface(
            "oep.wire.rvswd / oep.wire.swio".into(),
        )),
    }
}

/// en: Where to attach: the wire, the port's pins and line settings. The probe keeps no wiring
/// (host guide §5.3): a port is the `S` of the saved labels `S.swdio` / `S.swclk` / `S.swio` /
/// `S.nrst`, and its pins are found by those labels. Speed ceiling, idle clock and console
/// mechanism are the host's to choose (`None`: the probe's defaults, dmseq for a console).
/// ja: attach する場所。probe は配線を持たず、ポートは保存したラベルの `S`、ピンはラベルで引く。
#[derive(Debug, Clone)]
struct Place {
    wire: WireKind,
    pins: Option<(u16, u16)>,
    max_speed: Option<u32>,
    idle_clock: Option<u8>,
    /// The console mechanism the host chose, if any.
    mechanism: Option<ch32rv_oep::stream::Mechanism>,
}

impl Place {
    /// Attach options here, at most `max_speed_hz` (the command's).
    fn options(&self, halt: bool, max_speed_hz: Option<u32>) -> AttachOptions {
        let max_speed_hz = match (self.max_speed, max_speed_hz) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        AttachOptions {
            halt,
            max_speed_hz,
            pins: self.pins,
            idle_clock: self.idle_clock,
            reset: None,
        }
    }
}

/// Why no place was chosen, with the exit kind it is.
struct PlaceError {
    kind: ErrorKind,
    msg: String,
}

impl From<String> for PlaceError {
    fn from(msg: String) -> Self {
        PlaceError {
            kind: ErrorKind::TargetAmbiguous,
            msg,
        }
    }
}

impl From<PlaceError> for String {
    fn from(e: PlaceError) -> String {
        e.msg
    }
}

/// en: `--pins`: the pins given by role (`swdio`, `swclk`, `swio`, `nrst`, `rx`, `tx`), each a
/// channel name or number, used instead of a port's labels. Set once by `main`.
/// ja: `--pins`。役目ごとのピン(channel の名前か番号)。口のラベルの代わりに使う。
pub(crate) static PINS: std::sync::OnceLock<Vec<(String, String)>> = std::sync::OnceLock::new();

const PIN_ROLES: [&str; 6] = ["swdio", "swclk", "swio", "nrst", "rx", "tx"];

/// `role=pin,...` as (role, pin); an unknown role, a role twice or an empty pin is an error.
pub(crate) fn parse_pins(text: &str) -> Result<Vec<(String, String)>, String> {
    let mut out: Vec<(String, String)> = Vec::new();
    for part in text.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let Some((role, pin)) = part.split_once('=') else {
            return Err(format!("--pins: `{part}` is not role=pin"));
        };
        let role = role.trim().to_ascii_lowercase();
        let pin = pin.trim();
        if !PIN_ROLES.contains(&role.as_str()) {
            return Err(format!(
                "--pins: unknown role `{role}` (roles: {})",
                PIN_ROLES.join(", ")
            ));
        }
        if pin.is_empty() || out.iter().any(|(r, _)| *r == role) {
            return Err(format!("--pins: `{role}` given empty or twice"));
        }
        out.push((role, pin.to_owned()));
    }
    if out.is_empty() {
        return Err("--pins: no pins given".to_owned());
    }
    Ok(out)
}

/// en: The channel of `--pins`' `role`: a number as it is, else the channel whose name fn 0's
/// describe gives (`channel_name`, core §7.5), ASCII case aside. ja: `--pins` の役目の channel。
fn pin_channel(p: &mut Probe, role: &str) -> Result<Option<u16>, String> {
    let Some((_, pin)) = PINS.get().and_then(|v| v.iter().find(|(r, _)| r == role)) else {
        return Ok(None);
    };
    if let Ok(n) = pin.parse::<u16>() {
        return Ok(Some(n));
    }
    let names = p.describe(oep_core::FN).map_err(|e| e.to_string())?;
    names
        .iter()
        .filter(|t| t.tag == oep_core::tlvs::describe::CHANNEL_NAME && t.value.len() > 2)
        .find(|t| String::from_utf8_lossy(&t.value[2..]).eq_ignore_ascii_case(pin))
        .map(|t| Some(u16::from_le_bytes([t.value[0], t.value[1]])))
        .ok_or_else(|| format!("--pins: the probe has no pin `{pin}` (its channel names)"))
}

/// en: The place `--pins` gives (no labels read): `swio` makes a one-wire place, `swdio` with
/// `swclk` a two-wire one. ja: `--pins` の場所(ラベルを読まない)。
fn place_from_pins(p: &mut Probe, chip: Option<&str>) -> Result<Place, PlaceError> {
    let swio = pin_channel(p, "swio")?;
    let swdio = pin_channel(p, "swdio")?;
    let swclk = pin_channel(p, "swclk")?;
    let (wire, pins) = match (swio, swdio, swclk) {
        (Some(d), None, None) => (WireKind::Swio, (d, 0xFFFF)),
        (None, Some(d), Some(c)) => (WireKind::Rvswd, (d, c)),
        (None, Some(d), None) => (WireKind::Swio, (d, 0xFFFF)),
        _ => {
            return Err(PlaceError {
                kind: ErrorKind::Usage,
                msg: "--pins: give swio=<pin> (one wire) or swdio=<pin>,swclk=<pin> (two)"
                    .to_owned(),
            });
        }
    };
    let idle_clock = (wire == WireKind::Rvswd && chip_idles_low(chip))
        .then_some(ch32rv_oep::registry::wire_rvswd::enums::idle_clock::LOW);
    Ok(Place {
        wire,
        pins: Some(pins),
        max_speed: None,
        idle_clock,
        mechanism: None,
    })
}

/// Whether `--chip` names a family whose rvswd line must idle low.
fn chip_idles_low(chip: Option<&str>) -> bool {
    chip.is_some_and(|c| {
        ch32rv_target::Db::builtin()
            .families_for_chip_name(c)
            .iter()
            .any(|f| idles_low(f))
    })
}

/// en: Choose the port without attaching (host guide §5.3: resolving an address narrows probe and
/// port by names only and stops unless one is left; an attach to search could wake and reset a
/// target on rvswd). The port the address names (ASCII case aside, used as its labels write it);
/// an address with no port (`oep://<probe>`, or a serial port as it is) takes the probe's one
/// named port, as a convenience of this tool (§5.3 allows leaving a segment out when one is
/// left); two or more are ambiguous (exit 23). No port named by the labels: `--pins` gives them. The wire comes from
/// the port's labels (`S.swio`: one wire, `S.swclk`: two), else from `--chip`.
/// ja: attach せずに口を選ぶ。アドレスの口(大小文字を区別しない)、口の無いアドレスなら名前つきの
/// 口がちょうど 1 つのときそれ。名前つきの口が無ければ選べない。
fn choose_place(p: &mut Probe, a: &OepAddr, chip: Option<&str>) -> Result<Place, PlaceError> {
    use ch32rv_oep::config::{find_line, labels, ports_named};
    if PINS.get().is_some() {
        return place_from_pins(p, chip);
    }
    // en: A WCH-Link behind its broker has one place, its own debug lines, and no settings to
    // name it: the wire from the chip, the Link's lines as they are.
    // ja: ブローカーの裏の WCH-Link の場所は自分の debug の線だけで、名前を付ける設定も無い。
    if matches!(a, OepAddr::Wch(_)) {
        return Ok(Place {
            wire: pick_wire(p, chip).map_err(|e| e.to_string())?,
            pins: None,
            max_speed: None,
            idle_clock: None,
            mechanism: None,
        });
    }
    let labels = labels(p).map_err(|e| e.to_string())?;
    let ports = ports_named(&labels);
    let port = match a.port() {
        Some(name) => match ports.iter().find(|p| p.eq_ignore_ascii_case(name)) {
            Some(p) => p.clone(),
            None => {
                return Err(PlaceError {
                    kind: ErrorKind::DeviceNotFound,
                    msg: if ports.is_empty() {
                        format!("the probe names no ports, so not `{name}`: {NO_PORTS_HINT}")
                    } else {
                        format!(
                            "the probe has no port `{name}` (its ports: {})",
                            ports.join(", ")
                        )
                    },
                });
            }
        },
        None => match ports.as_slice() {
            [one] => one.clone(),
            [] => {
                return Err(PlaceError {
                    kind: ErrorKind::Usage,
                    msg: format!("the probe names no ports: {NO_PORTS_HINT}"),
                });
            }
            many => {
                return Err(PlaceError::from(format!(
                    "the probe has {} ports ({}): name one, oep://<probe>/<port>",
                    many.len(),
                    many.join(", ")
                )));
            }
        },
    };
    let line = |name: &str| find_line(&labels, &port, name);
    let has = |p: &mut Probe, k: WireKind| p.interface(k.interface()).is_ok();
    let wire = match (line("swio"), line("swclk")) {
        (Some(_), None) if has(p, WireKind::Swio) => WireKind::Swio,
        (None, Some(_)) if has(p, WireKind::Rvswd) => WireKind::Rvswd,
        _ => pick_wire(p, chip).map_err(|e| e.to_string())?,
    };
    let pins = match wire {
        WireKind::Rvswd => line("swdio").zip(line("swclk")),
        WireKind::Swio => line("swio").or_else(|| line("swdio")).map(|d| (d, 0xFFFF)),
    };
    // en: CH32L103's debug module resets while an rvswd line idles high, so its line idles low
    // (the old slots carried that; now it is the host's, measured by dev_oep 2026-10-16).
    // ja: L103 は rvswd の線を high で休ませると debug module がリセットされるので low にする。
    // The family comes from --chip, else from the target the address names (`<family>-<uid>`);
    // neither: [`attach_at`] learns it from the chip id and attaches again.
    let named = a
        .target()
        .and_then(|t| t.split_once('-'))
        .is_some_and(|(f, _)| idles_low(f));
    let idle_clock = (wire == WireKind::Rvswd
        && (named
            || chip.is_some_and(|c| {
                ch32rv_target::Db::builtin()
                    .families_for_chip_name(c)
                    .iter()
                    .any(|f| idles_low(f))
            })))
    .then_some(ch32rv_oep::registry::wire_rvswd::enums::idle_clock::LOW);
    Ok(Place {
        wire,
        pins,
        max_speed: None,
        idle_clock,
        mechanism: None,
    })
}

/// Whether a family's rvswd line must idle low (CH32L103: its debug module resets otherwise).
fn idles_low(family: &str) -> bool {
    family.eq_ignore_ascii_case("CH32L103")
}

/// en: An attach under reset, tried again: whether the hart is caught right after NRST is
/// released is a race against the firmware (measured on CH32L103, 2026-10-23: one try in several
/// got through), and while the family is unknown the rvswd rest is too - CH32L103's debug module
/// resets while the line rests high - so each round tries the probe's own rest and then low.
/// ja: リセットを押さえたままの attach をやり直す。離した直後に捕まえられるかは firmware との競争で、
/// 族が分からない間は rvswd の休ませ方も分からない(L103 は high だと DM がリセットされる)ので、
/// 毎回、probe の休ませ方と low を試す。
fn attach_under_reset_retrying(
    p: &mut Probe,
    wire: WireKind,
    options: AttachOptions,
) -> Result<ch32rv_oep::target::Attached, ch32rv_oep::session::OepError> {
    const ROUNDS: usize = 4;
    let low = ch32rv_oep::registry::wire_rvswd::enums::idle_clock::LOW;
    let rests: Vec<Option<u8>> = match (wire, options.idle_clock) {
        (WireKind::Rvswd, None) => vec![None, Some(low)],
        (_, rest) => vec![rest],
    };
    let mut last = None;
    for _ in 0..ROUNDS {
        for rest in &rests {
            let mut o = options;
            o.idle_clock = *rest;
            match attach(p, wire, o) {
                Ok(at) => return Ok(at),
                Err(e) => last = Some(e),
            }
        }
    }
    Err(last
        .unwrap_or_else(|| ch32rv_oep::session::OepError::Malformed("no attach was tried".into())))
}

/// en: An attach error from the probe or the session (busy, link, missing interface or pins), not
/// from the target: attaching again, under reset or later, does not help.
/// ja: target ではなく probe / session 側の attach の失敗(やり直しても変わらない)。
fn probe_side(e: &OepError) -> bool {
    matches!(
        e,
        OepError::Locked { .. }
            | OepError::Link(_)
            | OepError::NoInterface(_)
            | OepError::PinsNeeded { .. }
    )
}

/// en: `--attach-wait`: attach, halting, until the target answers or the deadline passes (the
/// user power-cycles it or presses its RESET meanwhile), so firmware that sleeps or takes the
/// debug pins after its boot wait is stopped inside that wait.
/// ja: `--attach-wait`。答えるか期限まで、止める attach を繰り返す(その間に電源か RESET)。
fn attach_waiting(
    p: &mut Probe,
    wire: WireKind,
    mut options: AttachOptions,
    deadline: std::time::Instant,
) -> Result<ch32rv_oep::target::Attached, ch32rv_oep::session::OepError> {
    options.halt = true;
    loop {
        match attach_at(p, wire, options) {
            Ok(at) => return Ok(at),
            // en: The probe or the session, not the target: waiting does not help.
            Err(e) if probe_side(&e) => return Err(e),
            Err(e) if std::time::Instant::now() >= deadline => return Err(e),
            Err(_) => {}
        }
    }
}

/// en: Attach; when the target that answers needs its rvswd line idling low ([`idles_low`]), the
/// place did not know it (no `--chip`, no family in the address), and the connection does not
/// rest low - the probe's setting `channel.{}.rest` (oep.wire.rvswd) turned its own choice off, or an older probe
/// answers no rest (oep-if-debug §3.1) - detach and attach again with idle_clock low: the first
/// attach was short enough to read the chip id before the debug module reset. A connection that
/// already existed is left as it is.
/// ja: attach し、答えた target が low で休ませる必要のある族なのに場所が知らず、接続の休ませ方も
/// low でなければ(probe の設定 `channel.{}.rest`(oep.wire.rvswd)が自動を切った、または休ませ方を答えない古い probe)、
/// detach して idle_clock low で attach し直す。既にあった接続はそのまま。
fn attach_at(
    p: &mut Probe,
    wire: WireKind,
    mut options: AttachOptions,
) -> Result<ch32rv_oep::target::Attached, ch32rv_oep::session::OepError> {
    let at = attach(p, wire, options)?;
    let family = family_of(at.wch_chip_id);
    let low = ch32rv_oep::registry::wire_rvswd::enums::idle_clock::LOW;
    if wire != WireKind::Rvswd
        || options.idle_clock.is_some()
        || at.existing
        || at.idle_clock == Some(low)
        || !family.is_some_and(|f| idles_low(&f))
    {
        return Ok(at);
    }
    detach(p, wire, at.connection)?;
    options.idle_clock = Some(low);
    attach(p, wire, options)
}

/// What to do when a probe names no ports (host guide §5.3: only `S.N` labels name ports).
const NO_PORTS_HINT: &str = "give its pins with --pins swdio=<pin>,swclk=<pin> (or swio=<pin>), or \
     label them `<port>.swdio` / `<port>.swclk` (or `<port>.swio`) with \
     `oep settings set <probe> core channel.<pin>.label=<port>.swdio ...`";

/// A part-number `--chip` against the chip id read ([`crate::session::settle`]).
fn chip_part(db: &ch32rv_target::Db, chip: &str, id: u32) -> Result<(), String> {
    crate::session::settle(
        crate::session::Says::Chip,
        db.match_chip_id(chip, id),
        "the detected",
        &format!(" (chip id 0x{id:08x})"),
    )
}

/// `--chip` against a chip id: the family, and a part number as that part.
pub(crate) fn chip_agrees(chip: &str, id: u32) -> Result<(), String> {
    let db = ch32rv_target::Db::builtin();
    let detected = match db.resolve_by_chip_id(id) {
        ch32rv_target::Resolution::Sku(s) => Some(s.family.clone()),
        ch32rv_target::Resolution::Family(f, _) => Some(f),
        ch32rv_target::Resolution::Unknown => None,
    };
    if let Some(d) = detected
        && !db
            .families_for_chip_name(chip)
            .iter()
            .any(|f| f.eq_ignore_ascii_case(&d))
    {
        return Err(format!(
            "--chip {chip} conflicts with the detected {d} (chip id 0x{id:08x})"
        ));
    }
    chip_part(&db, chip, id)
}

/// The DB family of the attached target, checked against `--chip` (fail-closed).
fn family(cli: &Cli, cmd: &str, chip_id: Option<u32>) -> Result<String, ExitCode> {
    let db = ch32rv_target::Db::builtin();
    let detected = chip_id.and_then(|id| match db.resolve_by_chip_id(id) {
        ch32rv_target::Resolution::Sku(s) => Some(s.family.clone()),
        ch32rv_target::Resolution::Family(f, _) => Some(f),
        ch32rv_target::Resolution::Unknown => None,
    });
    if let Some(Err(m)) = chip_id.map(|id| crate::session::check_image_chip(&db, id)) {
        return Err(fail(
            cli,
            cmd,
            ErrorKind::TargetAmbiguous,
            m,
            Some(crate::session::IMAGE_CHIP_HINT),
        ));
    }
    let requested = cli
        .chip
        .as_deref()
        .map(|c| (c, db.families_for_chip_name(c)));
    match (detected, requested) {
        (Some(d), Some((c, fams))) if !fams.iter().any(|f| f.eq_ignore_ascii_case(&d)) => {
            Err(fail(
                cli,
                cmd,
                ErrorKind::TargetAmbiguous,
                format!(
                    "--chip {c} conflicts with the detected {d} (chip id 0x{:08x})",
                    chip_id.unwrap_or(0)
                ),
                Some("pass the correct --chip, or omit it to use auto-detection"),
            ))
        }
        // A part number is checked as that part, not only its family.
        (Some(_), Some((c, _))) if let Some(Err(m)) = chip_id.map(|id| chip_part(&db, c, id)) => {
            Err(fail(
                cli,
                cmd,
                ErrorKind::TargetAmbiguous,
                m,
                Some("pass the correct --chip, or omit it to use auto-detection"),
            ))
        }
        (Some(d), _) => Ok(d),
        (None, Some((_, fams))) if fams.len() == 1 => Ok(fams[0].clone()),
        (None, Some((c, _))) => Err(fail(
            cli,
            cmd,
            ErrorKind::TargetNotInDb,
            format!("the probe read no chip id and --chip {c} does not name one family"),
            None,
        )),
        // A chip id the DB does not know is not-in-db; no chip id at all is no response.
        (None, None) => Err(match chip_id {
            Some(id) => fail(
                cli,
                cmd,
                ErrorKind::TargetNotInDb,
                format!("chip id 0x{id:08x} is not in the target DB"),
                Some("the part is not in this build's DB (`ch32rv db list`)"),
            ),
            None => fail(
                cli,
                cmd,
                ErrorKind::TargetNoResponse,
                "the probe read no chip id at attach",
                Some("check the wiring and power, or pass --chip to name the target"),
            ),
        }),
    }
}

/// en: The `flash` flags an OEP probe's path cannot honour (refused with exit 24 before it
/// connects): the loader's ([`crate::cmd_flash::loader_refusals`]), an attach that waits together
/// with one under reset (which has its own retries), `--reset halt`, and `--repeat` (its wait
/// for the next target looks through a WCH-Link only).
/// ja: OEP の経路で守れない `flash` のフラグ(つなぐ前に exit 24 で断る)。
pub(crate) fn flash_refusals(cli: &Cli, args: &FlashArgs) -> Vec<String> {
    let mut v = crate::cmd_flash::loader_refusals(args);
    if cli.attach_wait.is_some() && cli.connect_under_reset {
        v.push("--attach-wait".to_owned());
    }
    if args.reset == ch32rv_contract::policy::ResetPolicy::Halt {
        v.push("--reset halt".to_owned());
    }
    if args.repeat {
        v.push("--repeat".to_owned());
    }
    v
}

/// `flash` on an OEP probe.
pub(crate) fn flash(cli: &Cli, args: &FlashArgs, bytes: &[u8], a: &OepAddr) -> ExitCode {
    const CMD: &str = "flash";
    // A probe that announces itself on USB is flashed by its oep:// address, never through its raw
    // serial port (oep-workflow §3.4): the IDE lists its ports as oep:// ports.
    if let OepAddr::Serial(p) = a
        && port_of_oep_device(p)
    {
        return fail(
            cli,
            CMD,
            ErrorKind::Usage,
            format!("{p} is an OEP probe's serial port; flash it by its oep:// address instead"),
            Some("use oep://<probe>[/<port>] (`ch32rv arduino discovery` lists them)"),
        );
    }
    let _hold = match take_hold(cli, CMD, a) {
        Ok(h) => h,
        Err(c) => return c,
    };
    let mut p = match connect(cli, CMD, a) {
        Ok(p) => p,
        Err(c) => return c,
    };
    // The same probe reached on another serial port (its USB-Serial/JTAG, a UART bridge) is also
    // on USB as an OEP device, whose ports are the IDE's: its unit_id is that serial.
    if matches!(a, OepAddr::Serial(_)) && listed_on_usb(&mut p) {
        return fail(
            cli,
            CMD,
            ErrorKind::Usage,
            "this serial port belongs to an OEP probe that is also on USB as an OEP device; flash it by its oep:// address instead",
            Some("use oep://<probe>[/<port>] (`ch32rv arduino discovery` lists them)"),
        );
    }
    let serial = a.raw_serial() && single_serial(&mut p);
    if let Err(c) = open_session(cli, CMD, &mut p, serial) {
        return c;
    }
    let r = flash_in_session(cli, args, bytes, &mut p, a);
    // End on every path (flash_in_session has detached its connection): the lock is released.
    let _ = p.end();
    r
}

fn flash_in_session(
    cli: &Cli,
    args: &FlashArgs,
    bytes: &[u8],
    p: &mut Probe,
    a: &OepAddr,
) -> ExitCode {
    const CMD: &str = "flash";
    let place = match choose_place(p, a, cli.chip.as_deref()) {
        Ok(v) => v,
        Err(e) => {
            let hint = (e.kind == ErrorKind::TargetAmbiguous)
                .then_some("name the port with oep://<probe>/<port>");
            return fail(cli, CMD, e.kind, e.msg, hint);
        }
    };
    let max_speed_hz = match parse::speed(&cli.speed) {
        Ok((s, _)) => Some(speed_hz(s)),
        Err(m) => return fail(cli, CMD, ErrorKind::Usage, m, None),
    };
    let wire = place.wire;
    let mut warnings = Vec::new();
    // `--connect-under-reset`: the flash's own halting attach, holding the port's NRST line.
    let first = if cli.connect_under_reset {
        let mut o = place.options(true, max_speed_hz);
        match nrst_line(p, a) {
            Ok(ch) => o.reset = Some((ch, NRST_HOLD_MS)),
            Err(m) => {
                return fail(
                    cli,
                    CMD,
                    ErrorKind::CapabilityUnsupported,
                    m,
                    Some(NRST_HINT),
                );
            }
        }
        attach_under_reset_retrying(p, wire, o)
    } else if let Some(deadline) = crate::session::attach_wait_deadline() {
        attach_waiting(p, wire, place.options(true, max_speed_hz), deadline)
    } else {
        attach_at(p, wire, place.options(true, max_speed_hz))
    };
    let at = match first {
        Ok(a) => a,
        Err(e) if cli.connect_under_reset => return attach_fail(cli, CMD, e, wire, None),
        // en: A target that does not answer (a CH32V205 after its sketch's sleep / watchdog test:
        // transfer-failed, outcome 0x01, until an attach under reset, 2026-11-13) is attached
        // again holding the port's NRST line, when its label names one: the flash resets the part
        // itself right after, so holding it in reset first loses nothing.
        // ja: 答えない target は、口に NRST のラベルがあれば、NRST を押さえて attach し直す(flash は
        // すぐ自分で reset するので失うものは無い)。
        Err(e) if !probe_side(&e) => {
            let Ok(ch) = nrst_line(p, a) else {
                return attach_fail(
                    cli,
                    CMD,
                    e,
                    wire,
                    Some(
                        "for firmware that sleeps, takes the debug pins or crashes at boot: --attach-wait 20, and power-cycle the target or press its RESET while it waits; or wire the target's NRST to the probe and label it `<port>.nrst` (or give --pins nrst=<pin>): the flash then attaches holding it in reset",
                    ),
                );
            };
            let mut o = place.options(true, max_speed_hz);
            o.reset = Some((ch, NRST_HOLD_MS));
            match attach_under_reset_retrying(p, wire, o) {
                Ok(at) => {
                    warnings.push(ch32rv_contract::Warning {
                        code: "attached-under-reset".to_owned(),
                        msg: format!(
                            "{}; attached again holding the port's NRST line",
                            attach_text(&e)
                        ),
                    });
                    at
                }
                Err(e2) => {
                    let msg = match (&e, &e2) {
                        (OepError::Failed { .. }, OepError::Failed { outcome, .. }) => format!(
                            "the target did not answer the probe, not even with its NRST held (outcome 0x{outcome:02x})"
                        ),
                        _ => format!(
                            "{}; attached again holding NRST: {}",
                            attach_text(&e),
                            attach_text(&e2)
                        ),
                    };
                    let hint = no_answer_hint(wire, None);
                    return fail(
                        cli,
                        CMD,
                        ErrorKind::TransferFailed,
                        msg,
                        Some(hint.as_str()),
                    );
                }
            }
        }
        Err(e) => return oep_fail(cli, CMD, e),
    };
    // A broker that went away says why in its log (its stderr goes nowhere).
    let log_hint = a.broker_target().map(|t| {
        format!(
            "the probe's broker keeps a log: {}",
            crate::broker::log_path(&t.key()).display()
        )
    });
    let mut begun = false;
    let r = flash_attached(
        cli,
        args,
        bytes,
        p,
        (at.connection, at.wch_chip_id),
        log_hint,
        warnings,
        &mut begun,
    );
    // en: Refused before the write (another chip, read protection, too large): the attach had
    // halted the hart, and nothing after this would let it go on with its sketch.
    // ja: 書く前に断ったとき。attach が hart を止めているので、元のスケッチの続きを走らせる。
    if !begun && let Ok(mut t) = OepDtm::new(p, at.connection) {
        resume_after(&mut t);
    }
    let _ = detach(p, wire, at.connection);
    r
}

#[allow(clippy::too_many_arguments)]
fn flash_attached(
    cli: &Cli,
    args: &FlashArgs,
    bytes: &[u8],
    p: &mut Probe,
    (connection, chip_id): (u32, Option<u32>),
    log_hint: Option<String>,
    warnings: Vec<ch32rv_contract::Warning>,
    // Set once the flash goes past its checks and takes the hart over.
    begun: &mut bool,
) -> ExitCode {
    const CMD: &str = "flash";
    if !cli.json {
        for w in &warnings {
            eprintln!("warning[{}]: {}", w.code, w.msg);
        }
    }
    let mut t = match OepDtm::new(p, connection) {
        Ok(t) => t,
        Err(e) => return oep_fail(cli, CMD, e),
    };
    // en: An attach that gave no id (a CH32V103) is completed from memory, as for the other
    // commands ([`with_attached_reset`]); the flash attached halted, so the read needs no halt.
    // ja: ID を返さない attach(CH32V103)は、ほかのコマンドと同じくメモリから補う(halt 済み)。
    let chip_id = chip_id.or_else(|| {
        let mut halted = true;
        ch32rv_target::Db::builtin().chip_id_from_memory(|addr| {
            read_words_halting(&mut t, &mut halted, addr, 1)
                .ok()
                .and_then(|w| w.first().copied())
        })
    });
    let family = match family(cli, CMD, chip_id) {
        Ok(f) => f,
        Err(c) => return c,
    };
    let mut halted = true;
    if read_words_halting(&mut t, &mut halted, crate::cmd_isp::FLASH_OBR, 1).is_ok_and(|w| {
        w.first()
            .is_some_and(|v| v & crate::cmd_isp::OBR_RDPRT != 0)
    }) {
        let part = chip_id
            .and_then(|id| {
                crate::cmd_target::flashed_part(
                    &ch32rv_target::Db::builtin(),
                    id,
                    cli.chip.as_deref(),
                )
            })
            .map_or_else(|| family.clone(), |p| p.sku);
        return crate::cmd_flash::protected_refusal(cli, CMD, &part);
    }
    let Some(plan) = ch32rv_flash::loader::plan_for_family(&family) else {
        return fail(
            cli,
            CMD,
            ErrorKind::CapabilityUnsupported,
            format!("the device DB has no loader plan for {family}"),
            None,
        );
    };
    let bin_offset = match &args.at {
        Some(s) => match parse::u32_addr(s) {
            Ok(a) => Some(a),
            Err(m) => return fail(cli, CMD, ErrorKind::Usage, m, None),
        },
        None => None,
    };
    let image = match crate::cmd_flash::parse_image(
        bytes,
        args.format,
        &args.file,
        bin_offset,
        ch32rv_flash::CODE_FLASH_START,
    ) {
        Ok(i) => i,
        Err(e) => return fail(cli, CMD, ErrorKind::Usage, e.to_string(), None),
    };
    // en: Every segment inside code flash, as over a WCH-Link (0.46.0 and earlier took any
    // address here: an image at 0x1FFFF000 went to the loader as if it were code flash).
    // ja: 全 segment が code flash に入ること(0.46.0 までは確かめず、どの番地も loader に渡していた)。
    // The part's whole code flash when the DB knows it (zero-wait and after), else flash_bytes.
    let flash_bytes = chip_id.and_then(|id| {
        let db = ch32rv_target::Db::builtin();
        // Parts that share an ID share their geometry (db-gen refuses anything else), as over a
        // WCH-Link (session.rs flash_capacity): CH32V103R8 / CH32V006K8 resolve to no single SKU.
        let capacity = db
            .resolve_by_chip_id(id)
            .geometry()
            .map(|(flash, _)| flash)
            .filter(|f| *f > 0);
        crate::cmd_target::writable_flash(&db, id, cli.chip.as_deref(), capacity)
    });
    if let Some(size) = flash_bytes.filter(|s| *s > 0)
        && let Err(e) = image.check_within_flash(ch32rv_flash::CODE_FLASH_START, size)
    {
        return fail(
            cli,
            CMD,
            ErrorKind::Usage,
            e.to_string(),
            Some("wrong --chip or --at?"),
        );
    }
    if let Some(id) = chip_id
        && let Err((m, hint)) = crate::cmd_target::check_ram(
            &ch32rv_target::Db::builtin(),
            id,
            cli.chip.as_deref(),
            bytes,
        )
    {
        return fail(cli, CMD, ErrorKind::Usage, m, Some(hint));
    }
    // en: Halt before the first instruction, so a running watchdog cannot reset the part
    // mid-write - or, `--before halt`, where it runs: no reset, which a USB host sees on a board
    // that is a USB device (UIAPduino: its D- dropped, the hub took it for an unplug, retried the
    // enumeration of the halted chip and cut the port's power, which is the board's: a POR
    // mid-write); the watchdogs are frozen while it is halted. A running IWDG is stretched.
    // ja: 最初の命令の前で止める(watchdog に途中で reset させない)。`--before halt` は reset せずに
    // その場で(USB の板では reset を host が抜き差しと見て、ハブが口の電源を切った)。watchdog は止め、
    // 動いている IWDG は期限を延ばす。
    // `--before auto`: whether the target's USB is in use by a host (usb_host); a software USB's
    // D- is held low while it is halted. ja: USB がホストに使われているかで決める。
    *begun = true;
    let stop = crate::usb_host::decide(&mut t, &family, args.before);
    crate::usb_host::note(cli, args.before, &stop);
    let stopped = match stop.mode {
        crate::args::BeforeMode::Halt => crate::cmd_target::halt_in_place(&mut t, &family),
        _ => t.reset(ResetMode::HaltAtReset).map(|_| ()),
    };
    if let Err(e) = stopped {
        return fail(
            cli,
            CMD,
            ErrorKind::TransferFailed,
            format!("halt before writing: {e}"),
            None,
        );
    }
    // A chip erase comes before the loader, which stretches it again.
    crate::cmd_target::hold_watchdog(&mut t, &family);
    crate::cmd_target::stop_dma(&mut t, &family);
    let parked = family == "CH32H417" && park_v5f(&mut t);
    if parked && cli.verbose > 0 {
        eprintln!("note: before writing: core 1 (V5F) was running; halted it for the write");
    }
    let started = Instant::now();
    // `--preverify`: a target that already holds the image is not written (no erase, no wear);
    // the reset below still runs as asked. ja: 既に同じ中身なら書かない(reset は指定どおり)。
    let skipped = args.preverify
        && image.segments.iter().all(|seg| {
            let lo = seg.addr & !3;
            let words = (seg.addr + seg.data.len() as u32 - lo).div_ceil(4) as usize;
            t.read_words(lo, words).is_ok_and(|w| {
                let b: Vec<u8> = w.iter().flat_map(|w| w.to_le_bytes()).collect();
                let at = (seg.addr - lo) as usize;
                b[at..at + seg.data.len()] == seg.data[..]
            })
        });
    if !skipped
        && args.erase == ch32rv_contract::policy::EraseMode::Chip
        && let Err((kind, msg, hint)) = crate::cmd_flash::chip_erase_size(
            &family,
            Some(crate::cmd_flash::known_flash_bytes(chip_id)),
        )
        .map_err(|(k, m)| (k, m, None))
        .and_then(|size| {
            // A CH32H417 whose core 0 fails it gets it again through core 1. The error comes
            // back as text: its hint is taken while it is still typed.
            let mut hint = None;
            flash_dm_on(&mut t, Some(&family), |dm| {
                crate::cmd_flash::chip_erase_ops(dm, &family, size).inspect_err(|e| {
                    hint = crate::cmd_flash::LinkHint::link_hint(e);
                })
            })
            .map_err(|e| {
                (
                    ErrorKind::TransferFailed,
                    format!("erasing the chip failed: {e}"),
                    hint,
                )
            })
        })
    {
        return fail(cli, CMD, kind, msg, hint);
    }
    let report = if skipped {
        ch32rv_flash::loader::LoaderReport::default()
    } else {
        match ch32rv_flash::loader::program(&mut t, plan, &image.segments, &mut |_, _| {}) {
            Ok(r) => r,
            Err(e) => {
                let kind = crate::cmd_flash::loader_error_kind(&e);
                let hint = log_hint.filter(|_| kind != ErrorKind::VerifyMismatch);
                let hint = crate::cmd_flash::with_before_halt_hint(
                    stop.mode == crate::args::BeforeMode::ResetHalt,
                    kind,
                    hint.as_deref(),
                );
                // en: Locked whatever is tried: what the flash starts with resets the chip over
                // and over. ja: 何度やっても解錠できないなら、flash の先頭が reset を繰り返させている。
                let hint = match e {
                    ch32rv_flash::loader::LoaderError::StillLocked(_) => {
                        Some("if this repeats, the program in the flash may be resetting the chip over and over: `ch32rv recover --method unbrick` stops that, and erases all flash".to_owned())
                    }
                    _ => hint,
                };
                return fail(cli, CMD, kind, e.to_string(), hint.as_deref());
            }
        }
    };
    let secs = started.elapsed().as_secs_f64();
    // A verified reset (--confirm-run) that came back is a running target; a plain one says nothing.
    let running = (args.reset == ch32rv_contract::policy::ResetPolicy::Run
        && args.confirm_run.is_some())
    .then_some(true);
    if args.reset != ch32rv_contract::policy::ResetPolicy::Run
        && let Some(held) = stop.held
    {
        crate::usb_host::release(&mut t, held);
    }
    if parked && args.reset != ch32rv_contract::policy::ResetPolicy::Run {
        let _ = ch32rv_dmi::DebugModule::new(&mut OnHart::new(&mut t, 1)).resume();
        let _ = ch32rv_dmi::DtmAccess::dmi_write(&mut t, 0x10, 1);
    }
    if args.reset == ch32rv_contract::policy::ResetPolicy::Run {
        crate::cmd_target::clear_reset_flags(&mut t, &family);
        crate::cmd_flash::clear_left_triggers(&mut t);
        // `--confirm-run` asks the probe to check that the hart runs (exit 50 when it does not).
        let mode = if args.confirm_run.is_some() {
            ResetMode::RunVerified
        } else {
            ResetMode::Run
        };
        match t.reset(mode) {
            Ok(_) => {
                if args.confirm_run == Some(ch32rv_contract::policy::ConfirmRunMode::Pc)
                    && crate::cmd_flash::stays_at_reset_vector(&mut t)
                {
                    return fail(
                        cli,
                        CMD,
                        ErrorKind::NotRunningAfterWrite,
                        "programmed and verified, but the target does not get past its reset vector",
                        None,
                    );
                }
            }
            Err(e @ ch32rv_dmi::DmiError::NotReached(_)) => {
                return fail(
                    cli,
                    CMD,
                    ErrorKind::NotRunningAfterWrite,
                    format!("target not running after reset: {e}"),
                    None,
                );
            }
            Err(e) => {
                return fail(
                    cli,
                    CMD,
                    ErrorKind::TransferFailed,
                    format!("reset: {e}"),
                    None,
                );
            }
        }
    }
    let part = chip_id.and_then(|id| {
        crate::cmd_target::flashed_part(&ch32rv_target::Db::builtin(), id, cli.chip.as_deref())
    });
    let total = image.total_len();
    let (scope, store) = crate::cmd_flash::loader_erase_report(args.erase, bytes);
    if cli.json {
        let mut env = ResultEnvelope::success(CMD);
        env.warnings = warnings;
        env.result = Some(serde_json::json!({
            "flash": {
                "bytes": total,
                "programmer": "oep-loader",
                "family": family,
                "sku": part.as_ref().map(|p| p.sku.clone()),
                "chip_id": chip_id.map(|c| format!("0x{c:08x}")),
                "pages": report.pages,
                "rewritten": report.rewritten,
                "restarted_runs": report.restarted_runs,
                // Every page is read back after it is written: verified, or the run failed.
                "verified": true,
                "skipped": skipped,
                "scope": if skipped { "none" } else { scope },
                "running": running,
                "seconds": secs,
            }
        }));
        if !skipped && let (Some(st), Some(r)) = (store, env.result.as_mut()) {
            r["flash"]["store"] = st;
        }
        crate::print_envelope(&env)
    } else if skipped {
        println!("preverify: target already matches - skipped");
        ExitCode::SUCCESS
    } else {
        println!(
            "flashed {total} bytes to {} over OEP in {secs:.2} s: {} page(s), {} rewritten, {} run(s) re-issued, verified",
            crate::cmd_target::flashed_to(&family, part.as_ref(), cli.chip.as_deref()),
            report.pages,
            report.rewritten,
            report.restarted_runs
        );
        ExitCode::SUCCESS
    }
}

/// en: `--chip` against a chip id, for callers that report in text (the Arduino monitor): the DB
/// family when the id resolves, an error when it contradicts `chip`.
/// ja: chip id と `--chip` の照合(文字で報告する呼び出し側向け)。
fn check_family_text(chip_id: Option<u32>, chip: Option<&str>) -> Result<Option<String>, String> {
    let db = ch32rv_target::Db::builtin();
    let detected = chip_id.and_then(|id| match db.resolve_by_chip_id(id) {
        ch32rv_target::Resolution::Sku(s) => Some(s.family.clone()),
        ch32rv_target::Resolution::Family(f, _) => Some(f),
        ch32rv_target::Resolution::Unknown => None,
    });
    if let (Some(id), Some(c)) = (chip_id, chip) {
        chip_agrees(c, id)?;
    }
    if let Some(id) = chip_id {
        crate::session::check_image_chip(&db, id)?;
    }
    Ok(detected)
}

/// en: `--speed`'s step as the OEP attach's speed ceiling (the WCH-Link steps: 400 kHz, 4 MHz,
/// 6 MHz). ja: `--speed` の段を OEP の attach の上限に。
pub(crate) fn speed_hz(s: ch32rv_wchlink::Speed) -> u32 {
    match s {
        ch32rv_wchlink::Speed::Low => 400_000,
        ch32rv_wchlink::Speed::Medium => 4_000_000,
        ch32rv_wchlink::Speed::High => 6_000_000,
    }
}

/// What the Arduino monitor streams from an OEP probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StreamWanted {
    /// The target's console, by mechanism (needs a connection).
    Console(ch32rv_oep::stream::Mechanism),
    /// The target's console by dmseq (`monitor` without --source), the host's default.
    ConsoleDefault,
    /// The fixture's UART at this baud (no connection needed).
    FixtureUart(u32),
    /// SEGGER RTT in the target's RAM, run by ch32rv over the probe's riscv-dm (the probe's
    /// console has no RTT mechanism; the host halts the hart briefly per poll, as on a WCH-Link).
    Rtt,
}

/// en: RTT over an OEP probe's riscv-dm (`crate::source::rtt_*`): run control through the probe's
/// own ops (its resume lets it poll its consoles again), memory by block reads and Debug Module
/// writes.
/// ja: OEP の probe の riscv-dm の上の RTT。run control は probe の op(その resume で probe は console の
/// poll に戻る)、memory は block 読みと Debug Module の書き込み。
// en: Only the probe's own operations between halt and resume (and DMSTATUS reads, which write
// nothing): its block ops borrow s0 / s1 / a0 / a1 and put them back on its resume, but a raw DMI
// write from the host makes it drop what it kept (oep-probe-arduino ac3e026, `writeDmi`), and the
// target then runs on with the probe's addresses in s0 (a CH32X035 sketch faulted in its loop,
// 2026-10-01). So: no `DebugModule` memory access, no dpc read around the resume.
// ja: halt から resume までは probe の op だけを使う(DMSTATUS の読み出しは何も書かないので可)。
// host の raw DMI write があると probe は退避した s0 / s1 / a0 / a1 を捨て、target は probe の番地を
// s0 に持ったまま走る(X035 の sketch が落ちた)。
impl crate::source::RttTarget for OepDtm<'_> {
    fn is_halted(&mut self) -> Result<bool, ch32rv_dmi::DmiError> {
        ch32rv_dmi::DebugModule::new(self).is_halted()
    }

    fn halt(&mut self) -> Result<(), ch32rv_dmi::DmiError> {
        TargetAccess::halt(self)
    }

    fn resume(&mut self) -> Result<(), ch32rv_dmi::DmiError> {
        // A resume that does not take (the CH32V006 now and then) is asked again while the hart is
        // still halted; the dpc check of `resume_ch32` would be a raw abstract command.
        for _ in 0..8 {
            match TargetAccess::resume_once(self) {
                Ok(()) => return Ok(()),
                Err(ch32rv_dmi::DmiError::OperationFailed(_)) => {
                    if !ch32rv_dmi::DebugModule::new(self).is_halted()? {
                        return Ok(());
                    }
                }
                Err(e) => return Err(e),
            }
        }
        Err(ch32rv_dmi::DmiError::OperationFailed(
            "hart did not resume".to_owned(),
        ))
    }

    fn read(&mut self, addr: u32, len: u32) -> Result<Vec<u8>, ch32rv_dmi::DmiError> {
        let start = addr & !3;
        let end = addr.saturating_add(len).saturating_add(3) & !3;
        let words = self.read_words(start, ((end - start) / 4) as usize)?;
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        let from = (addr - start) as usize;
        Ok(bytes
            .get(from..from + len as usize)
            .map(<[u8]>::to_vec)
            .unwrap_or_default())
    }

    fn write(&mut self, addr: u32, data: &[u8]) -> Result<(), ch32rv_dmi::DmiError> {
        if data.is_empty() {
            return Ok(());
        }
        // Whole words through the probe's block write; the bytes around an unaligned edge are
        // read first and written back as they were.
        let start = addr & !3;
        let end = addr.saturating_add(data.len() as u32).saturating_add(3) & !3;
        let mut bytes = if start == addr && end - start == data.len() as u32 {
            vec![0; data.len()]
        } else {
            self.read(start, end - start)?
        };
        let from = (addr - start) as usize;
        if let Some(dst) = bytes.get_mut(from..from + data.len()) {
            dst.copy_from_slice(data);
        }
        let words: Vec<u32> = bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_le_bytes(*c))
            .collect();
        self.write_words(start, &words)
    }
}

/// en: A stream on an OEP probe, through the probe's broker, for the Arduino monitor: the target
/// console (attached without halting - a running target is watched, not stopped - at the port the
/// address names, read from the last reset mark) or the fixture UART (its
/// speed set by `oep.fixture.uart` configure). Dropping it detaches and ends the session (the
/// broker would release both anyway when this client leaves).
/// ja: OEP の probe のストリーム(ブローカー経由、Arduino monitor 用)。target の console(止めずに
/// attach、場所は address か板の家系で選ぶ、最後の reset の mark から読む)か fixture の UART(速さは
/// configure で決める)。drop で detach と end(client が抜ければブローカーも外す)。
pub(crate) struct ConsoleSession {
    probe: Probe,
    stream: Backing,
    /// The connection to detach at the end (the console's), if any.
    attached: Option<(WireKind, u32)>,
    max_read: u16,
    /// Where a console attached and with which mechanism, to attach again after a lost line.
    relink: Option<(Place, ch32rv_oep::stream::Mechanism)>,
    /// Since when the console has read nothing (its stream is checked after RELINK_CHECK).
    quiet_since: Instant,
    /// The attach's speed ceiling (`--speed`, the monitor's `speed` setting), relinks included.
    max_speed_hz: Option<u32>,
    /// What is read, as `--source` names it (the mechanism chosen when none was given).
    source_name: &'static str,
    /// The last byte handed out was not a line end (a discard there breaks the line).
    mid_line: bool,
    losses: crate::source::Losses,
}

/// en: A chunk's bytes with a line end put where output is missing mid-line: bytes gone before they
/// were read (the chunk's gap), and what the target discarded (dmseq's D,
/// reported as a lost mark with detail target_discard: oep-if-console §2), as the WCH-Link path
/// does from the frame's D (source.rs).
/// ja: 行の途中で出力が欠けた所(読む前に消えた分と、target が捨てた分)に改行を入れる
/// (WCH-Link 経由と同じ)。
fn with_breaks(c: ch32rv_oep::stream::Chunk, mid_line: &mut bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(c.data.len() + c.breaks.len());
    if c.gap > 0 && *mid_line {
        out.push(b'\n');
        *mid_line = false;
    }
    let mut at = c.breaks.iter().peekable();
    for (i, &b) in c.data.iter().enumerate() {
        while at.next_if(|&&x| x <= i).is_some() {
            if *mid_line {
                out.push(b'\n');
                *mid_line = false;
            }
        }
        out.push(b);
        *mid_line = b != b'\n';
    }
    out
}

/// What a chunk says did not arrive.
fn count_losses(c: &ch32rv_oep::stream::Chunk, losses: &mut crate::source::Losses) {
    losses.lost(c.gap);
    for &at in &c.breaks {
        if at > 0 {
            losses.heard();
        }
        losses.discarded();
    }
    if !c.data.is_empty() {
        losses.heard();
    }
}

/// How long a console reads nothing before the monitor checks that its stream is still open.
const RELINK_CHECK: Duration = Duration::from_secs(1);

/// Where a [`ConsoleSession`]'s bytes come from.
enum Backing {
    /// A position stream the probe keeps (console / fixture UART).
    Stream(ch32rv_oep::stream::PosStream),
    /// RTT the host runs: the connection, what OepDtm learned, the channels, input not yet taken.
    Rtt {
        connection: u32,
        parts: (u16, usize, u32, ch32rv_oep::target::Offered),
        channels: crate::source::RttChannels,
        input: Vec<u8>,
        /// The hart RTT runs through: 0 by the probe's ops, else that hart over raw DMI.
        hart: u32,
    },
}

/// en: Why a monitor's source did not open. ja: monitor の source が開かなかった理由。
#[derive(Debug)]
pub(crate) enum NotOpen {
    /// en: Another session, or another ch32rv, has the probe: it opens once that one lets go.
    /// ja: ほかの session か ch32rv が probe を使っている(手放せば開ける)。
    Busy(String),
    Failed(String),
}

impl From<String> for NotOpen {
    fn from(m: String) -> Self {
        NotOpen::Failed(m)
    }
}

impl From<&str> for NotOpen {
    fn from(m: &str) -> Self {
        NotOpen::Failed(m.to_owned())
    }
}

impl From<crate::broker::ClientLinkError> for NotOpen {
    fn from(e: crate::broker::ClientLinkError) -> Self {
        if e.busy {
            NotOpen::Busy(e.msg)
        } else {
            NotOpen::Failed(e.msg)
        }
    }
}

impl From<OepError> for NotOpen {
    fn from(e: OepError) -> Self {
        match e {
            OepError::Locked { owner, .. } => NotOpen::Busy(held_text(owner.as_deref())),
            e => NotOpen::Failed(e.to_string()),
        }
    }
}

impl From<crate::session::SessionError> for NotOpen {
    fn from(e: crate::session::SessionError) -> Self {
        match e.in_use() {
            Some(who) => NotOpen::Busy(held_text(Some(who))),
            None => NotOpen::Failed(e.with_fix()),
        }
    }
}

impl From<NotOpen> for String {
    fn from(e: NotOpen) -> Self {
        match e {
            NotOpen::Busy(m) | NotOpen::Failed(m) => m,
        }
    }
}

/// en: Who holds the probe, without the lease left: a holder that keeps renewing reads the same
/// each time. ja: probe の持ち主。残りの lease は言わない(更新し続ける相手でも同じ文になる)。
pub(crate) fn held_text(owner: Option<&str>) -> String {
    match owner {
        Some(o) => format!("another session holds the probe ({o})"),
        None => "another session holds the probe".to_owned(),
    }
}

/// An attach that failed for a monitor.
fn attach_not_open(e: OepError) -> NotOpen {
    match e {
        OepError::Locked { .. } => e.into(),
        e => NotOpen::Failed(attach_text(&e)),
    }
}

/// en: A monitor of the command line whose source did not open: exit 13 while another holds the
/// probe (after `--lock-timeout`), else `otherwise`.
/// ja: コマンドの monitor の source が開かなかった。他が持っていれば exit 13、ほかは `otherwise`。
pub(crate) fn not_open_fail(cli: &Cli, cmd: &str, e: NotOpen, otherwise: ErrorKind) -> ExitCode {
    match e {
        NotOpen::Busy(m) => fail(cli, cmd, ErrorKind::DeviceBusy, m, Some(HELD_HINT)),
        NotOpen::Failed(m) => fail(cli, cmd, otherwise, m, None),
    }
}

/// en: A monitor's link to the probe through its broker, with a session open (shared).
/// ja: monitor の probe への link(ブローカー経由)と、開いた session(相乗り)。
fn monitor_probe(a: &OepAddr) -> Result<Probe, NotOpen> {
    crate::cmd_arduino::mlog(format_args!("oep: linking to the broker"));
    let mut link = match (a.broker_target(), a) {
        (Some(t), _) => crate::broker::client_link_for(&t)?,
        (
            None,
            OepAddr::Named {
                route: Route::Broker(t),
                ..
            },
        ) => open_broker_directly(t).map_err(|(_, m)| m)?,
        (None, _) => return Err("no route".into()),
    };
    crate::cmd_arduino::mlog(format_args!("oep: broker link up"));
    apply_timeout(&mut link);
    let mut probe = Probe::connect(link).map_err(|e| e.to_string())?;
    crate::cmd_arduino::mlog(format_args!("oep: probe connected"));
    probe.set_share(true);
    if let Some(place) = a.place() {
        verify_unit(&mut probe, &place.unit)?;
    }
    let owner = format!("ch32rv monitor pid {}", std::process::id());
    // A probe on TCP may still be held by another host's session - a broker on its other
    // transport lingering after its last client, ending it seconds later: wait out its
    // lease as the other commands do (a broker answers open itself and never refuses).
    open_with_lock_rule(&mut probe, false, &owner, 3000)?;
    crate::cmd_arduino::mlog(format_args!("oep: session open"));
    Ok(probe)
}

/// en: Whether a monitor can reach the probe at all: `auto` asks first, since each path of its own
/// may be missing. ja: monitor が probe に届くか。`auto` は経路が無くてもよいので、先に確かめる。
pub(crate) fn monitor_reaches(a: &OepAddr) -> Result<(), NotOpen> {
    let _ = monitor_probe(a)?.end();
    Ok(())
}

/// en: The target's mailbox (DATA0 / DATA1) read through the probe's riscv-dm, without halting
/// and without answering: `auto` tells the sketch's console framing from the words a target
/// posts, then opens the probe's console with that mechanism (instead of trying each one for
/// seconds: a dmdata sketch's first line came 6.9 s after the open, 2026-12-01).
/// ja: probe の riscv-dm で郵便受けを読む(止めず、答えない)。`auto` は target の置いた語の形で
/// console の方式を決め、その方式で console を開く(方式を秒単位で順に試すと、dmdata の最初の行が
/// 6.9 秒後だった)。
pub(crate) struct MailboxPeek {
    probe: Probe,
    wire: WireKind,
    connection: u32,
    parts: (u16, usize, u32, ch32rv_oep::target::Offered),
}

impl MailboxPeek {
    pub(crate) fn open(
        a: &OepAddr,
        chip: Option<&str>,
        max_speed_hz: Option<u32>,
    ) -> Result<Self, NotOpen> {
        let mut probe = monitor_probe(a)?;
        let place = choose_place(&mut probe, a, chip).map_err(String::from)?;
        let wire = place.wire;
        let at = attach_at(&mut probe, wire, place.options(false, max_speed_hz))
            .map_err(attach_not_open)?;
        check_family_text(at.wch_chip_id, chip)?;
        let parts = OepDtm::new(&mut probe, at.connection)
            .map_err(|e| e.to_string())?
            .parts();
        Ok(MailboxPeek {
            probe,
            wire,
            connection: at.connection,
            parts,
        })
    }

    /// DATA0 and DATA1 as they are (read only).
    pub(crate) fn words(&mut self) -> Result<(u32, u32), String> {
        use ch32rv_dmi::DtmAccess;
        let mut t = OepDtm::from_parts(&mut self.probe, self.connection, self.parts);
        let d0 = t.dmi_read(0x04).map_err(|e| e.to_string())?;
        let d1 = t.dmi_read(0x05).map_err(|e| e.to_string())?;
        Ok((d0, d1))
    }

    /// Write DATA0 = 0 (a word no framing has, left by attach or flash, is emptied).
    pub(crate) fn clear(&mut self) {
        use ch32rv_dmi::DtmAccess;
        let mut t = OepDtm::from_parts(&mut self.probe, self.connection, self.parts);
        let _ = t.dmi_write(0x04, 0);
    }
}

impl Drop for MailboxPeek {
    fn drop(&mut self) {
        let _ = detach(&mut self.probe, self.wire, self.connection);
        let _ = self.probe.end();
    }
}

impl ConsoleSession {
    pub(crate) fn open(
        a: &OepAddr,
        wanted: StreamWanted,
        chip: Option<&str>,
        max_speed_hz: Option<u32>,
    ) -> Result<Self, NotOpen> {
        let mut probe = monitor_probe(a)?;
        let mut relink = None;
        let mut source_name = match wanted {
            StreamWanted::FixtureUart(_) => "fixture-uart",
            StreamWanted::Rtt => "rtt",
            StreamWanted::Console(m) => m.name(),
            StreamWanted::ConsoleDefault => "dmseq",
        };
        let (stream, attached) = match wanted {
            StreamWanted::FixtureUart(baud) => {
                let pins = uart_pins(&mut probe, a);
                let (s, _) = ch32rv_oep::stream::PosStream::open_uart(&mut probe, baud, pins).map_err(
                    |e| match e {
                        OepError::Rejected { reason, .. }
                            if reason == ch32rv_oep::registry::reject_reasons::UNAVAILABLE =>
                        {
                            "the probe's fixture UART has no pins: label its channels `<port>.rx` (and `<port>.tx` where the target's RX is wired)".to_owned()
                        }
                        OepError::NoInterface(_) => "this OEP probe has no fixture UART".to_owned(),
                        e => format!("fixture UART: {e}"),
                    },
                )?;
                // Like the console: from the last reset mark (else now), not the oldest kept byte.
                let mut s = s;
                s.start_at_last_reset(&mut probe)
                    .map_err(|e| e.to_string())?;
                (Backing::Stream(s), None)
            }
            StreamWanted::Rtt => {
                let place = choose_place(&mut probe, a, chip).map_err(String::from)?;
                crate::cmd_arduino::mlog(format_args!("oep: place chosen"));
                let wire = place.wire;
                let at = attach_at(&mut probe, wire, place.options(false, max_speed_hz))
                    .map_err(attach_not_open)?;
                check_family_text(at.wch_chip_id, chip)?;
                let mut t = OepDtm::new(&mut probe, at.connection).map_err(|e| e.to_string())?;
                let mut warnings = Vec::new();
                let window = crate::source::rtt_window(at.wch_chip_id);
                let found = crate::source::rtt_find(&mut t, window, &mut warnings);
                // rtt_find leaves the hart halted (found or not): let it run again.
                let resumed = crate::source::RttTarget::resume(&mut t);
                // en: A CH32H417 running a V5F build (the sketch on core 1, core 0 waiting in wfi)
                // answers no memory access through core 0 (cmderr 3, 2026-11-13): run RTT through
                // core 1, the core that writes the rings.
                // ja: V5F のビルドが走る H417 は core 0 からメモリを読めない。RTT は core 1 越しに。
                let (channels, hart) = match found {
                    Err(crate::source::OpenError::Dmi(e0))
                        if family_of(at.wch_chip_id).as_deref() == Some("CH32H417") =>
                    {
                        resumed.map_err(|e| format!("resume after the RTT scan: {e}"))?;
                        let mut h = HartRtt(OnHart { t: &mut t, hart: 1 });
                        let found = crate::source::rtt_find(&mut h, window, &mut warnings);
                        let resumed = crate::source::RttTarget::resume(&mut h);
                        let channels = found.map_err(|e1| format!("{e0}; through core 1: {e1}"))?;
                        resumed.map_err(|e| format!("resume core 1 after the RTT scan: {e}"))?;
                        (channels, 1)
                    }
                    found => {
                        let channels = found.map_err(|e| e.to_string())?;
                        resumed.map_err(|e| format!("resume after the RTT scan: {e}"))?;
                        (channels, 0)
                    }
                };
                for w in warnings {
                    eprintln!("warning[{}]: {}", w.code, w.msg);
                }
                let parts = t.parts();
                (
                    Backing::Rtt {
                        connection: at.connection,
                        parts,
                        channels,
                        input: Vec::new(),
                        hart,
                    },
                    Some((wire, at.connection)),
                )
            }
            StreamWanted::Console(_) | StreamWanted::ConsoleDefault => {
                let place = choose_place(&mut probe, a, chip).map_err(String::from)?;
                crate::cmd_arduino::mlog(format_args!("oep: place chosen"));
                let mech = match wanted {
                    StreamWanted::Console(m) => m,
                    _ => place
                        .mechanism
                        .unwrap_or(ch32rv_oep::stream::Mechanism::Dmseq),
                };
                source_name = mech.name();
                let wire = place.wire;
                crate::cmd_arduino::mlog(format_args!("oep: attaching ({wire:?})"));
                let at = attach_at(&mut probe, wire, place.options(false, max_speed_hz))
                    .map_err(attach_not_open);
                crate::cmd_arduino::mlog(format_args!(
                    "oep: attach {:?}",
                    at.as_ref().map(|a| (a.connection, a.existing))
                ));
                let at = at?;
                check_family_text(at.wch_chip_id, chip)?;
                let s =
                    ch32rv_oep::stream::PosStream::open_console(&mut probe, at.connection, mech)
                        .map_err(|e| e.to_string());
                crate::cmd_arduino::mlog(format_args!(
                    "oep: console open {:?}",
                    s.as_ref().map(|_| ())
                ));
                let mut s = s?;
                let r = s.start_at_last_reset(&mut probe).map_err(|e| e.to_string());
                crate::cmd_arduino::mlog(format_args!("oep: from the last reset mark {r:?}"));
                r?;
                relink = Some((place, mech));
                (Backing::Stream(s), Some((wire, at.connection)))
            }
        };
        let max_read = probe.limits().max_frame.saturating_sub(14).clamp(16, 1000);
        Ok(ConsoleSession {
            probe,
            stream,
            attached,
            max_read,
            relink,
            quiet_since: Instant::now(),
            max_speed_hz,
            source_name,
            mid_line: false,
            losses: Default::default(),
        })
    }

    /// What of the target's output did not arrive ([`crate::source::Losses::take`]).
    pub(crate) fn take_losses(&mut self, last: bool) -> Vec<(&'static str, String)> {
        self.losses.take(last)
    }

    /// What arrived since the last poll (RTT: one exchange, which also hands over pending input).
    pub(crate) fn poll(&mut self) -> Result<Vec<u8>, String> {
        match &mut self.stream {
            Backing::Stream(s) => {
                // A closed stream answers no_resource (oep-if-console §1): its connection was
                // lost and closed - attach again and reopen.
                let data = match s.poll(&mut self.probe, self.max_read) {
                    Err(OepError::Rejected { reason, .. })
                        if reason == ch32rv_oep::registry::reject_reasons::NO_RESOURCE =>
                    {
                        self.quiet_since = Instant::now();
                        self.relink()?;
                        return Ok(Vec::new());
                    }
                    r => {
                        let c = r.map_err(|e| e.to_string())?;
                        count_losses(&c, &mut self.losses);
                        with_breaks(c, &mut self.mid_line)
                    }
                };
                if !data.is_empty() {
                    self.quiet_since = Instant::now();
                } else if self.quiet_since.elapsed() >= RELINK_CHECK {
                    self.quiet_since = Instant::now();
                    self.relink_if_closed()?;
                }
                Ok(data)
            }
            Backing::Rtt {
                connection,
                parts,
                channels,
                input,
                hart,
            } => {
                let mut t = OepDtm::from_parts(&mut self.probe, *connection, *parts);
                if *hart == 0 {
                    crate::source::rtt_poll(&mut t, *channels, input)
                } else {
                    let mut h = HartRtt(OnHart {
                        t: &mut t,
                        hart: *hart,
                    });
                    crate::source::rtt_poll(&mut h, *channels, input)
                }
                .map_err(|e| e.to_string())
            }
        }
    }

    /// en: A console that went quiet: if its stream was closed - the probe gave up on a lost line
    /// and closed the connection (oep-if-debug §2, P1: it no longer wakes a live line on its own,
    /// so a board reset or sleep can end it) - attach again (a host-requested attach may wake the
    /// line) and reopen the console, which comes back under a new stream number from the oldest byte kept.
    /// ja: 黙った console のストリームが閉じていたら(probe が線を失って接続を閉じた)、attach し直して
    /// console を開き直す(新しい番号で、残っている最古から)。
    fn relink_if_closed(&mut self) -> Result<(), String> {
        let (Backing::Stream(s), Some((place, mech))) = (&mut self.stream, &self.relink) else {
            return Ok(());
        };
        // en: A broker from before STREAMS (ch32rv 0.20.0's WCH-Link broker) rejects it as
        // unknown or unsupported: take the stream as still open rather than stopping the monitor.
        // ja: STREAMS を知らない古いブローカーは断る。止めずに「開いている」とみなす。
        let open = match s.is_open(&mut self.probe) {
            Err(OepError::Rejected { reason, .. })
                if reason == ch32rv_oep::registry::reject_reasons::UNKNOWN_OPERATION
                    || reason == ch32rv_oep::registry::reject_reasons::UNSUPPORTED =>
            {
                None
            }
            r => r.map_err(|e| e.to_string())?,
        };
        let _ = (place, mech);
        if open != Some(false) {
            return Ok(());
        }
        self.relink()
    }

    /// en: Attach again and open the console anew (a new connection and a new stream: numbers
    /// are not reused, core §9), reading from its oldest byte. Not back yet (still in reset,
    /// unplugged): left for the next quiet check. ja: attach し直して console を新しく開く。
    fn relink(&mut self) -> Result<(), String> {
        let (Backing::Stream(s), Some((place, mech))) = (&mut self.stream, &self.relink) else {
            return Ok(());
        };
        let Ok(at) = attach_at(
            &mut self.probe,
            place.wire,
            place.options(false, self.max_speed_hz),
        ) else {
            return Ok(());
        };
        s.reopen_console(&mut self.probe, at.connection, *mech)
            .map_err(|e| e.to_string())?;
        self.attached = Some((place.wire, at.connection));
        eprintln!("monitor: the target's debug line was lost; attached again");
        crate::cmd_arduino::mlog(format_args!(
            "the target's debug line was lost; attached again"
        ));
        Ok(())
    }

    /// Send input; returns how many bytes were taken (resend the rest later). RTT keeps it and
    /// hands it to the target's down ring on the next polls.
    pub(crate) fn write(&mut self, data: &[u8]) -> Result<usize, String> {
        let no_resource = |e: &OepError| {
            matches!(e, OepError::Rejected { reason, .. }
                if *reason == ch32rv_oep::registry::reject_reasons::NO_RESOURCE)
        };
        match &mut self.stream {
            // en: A closed stream answers no_resource (oep-if-console §1) to a write as to a
            // poll: the target slept or reset and the probe closed its connection. Attach again
            // as a poll does and hand the input to the new stream; while the target is not back
            // the input is dropped (a test resends its line), not the monitor ended - a CH32V203
            // in a 1.8 s standby ended the monitor at its first `ping` (reason 0x0a, 2026-11-13).
            // ja: 閉じたストリームへの書き込みも no_resource で断られる(target が寝た / reset した)。
            // poll と同じく attach し直して新しいストリームへ渡す。戻っていなければ捨てる(monitor は
            // 終えない)。
            Backing::Stream(s) => match s.write(&mut self.probe, data) {
                Err(e) if no_resource(&e) => {
                    self.quiet_since = Instant::now();
                    self.relink()?;
                    let Backing::Stream(s) = &mut self.stream else {
                        return Ok(data.len());
                    };
                    match s.write(&mut self.probe, data) {
                        Err(e) if no_resource(&e) => Ok(data.len()),
                        r => r.map_err(|e| e.to_string()),
                    }
                }
                r => r.map_err(|e| e.to_string()),
            },
            Backing::Rtt { input, .. } => {
                input.extend_from_slice(data);
                Ok(data.len())
            }
        }
    }

    /// The fixture UART's new speed (the monitor's baudrate changed while open).
    pub(crate) fn set_baud(&mut self, baud: u32) -> Result<(), String> {
        match &self.stream {
            Backing::Stream(s) => s
                .configure_baud(&mut self.probe, baud)
                .map(|_| ())
                .map_err(|e| e.to_string()),
            Backing::Rtt { .. } => Ok(()),
        }
    }

    /// What is read, as `--source` names it.
    pub(crate) fn source_name(&self) -> &'static str {
        self.source_name
    }

    /// Whether this session is RTT (polled at RTT's pace: each poll halts the hart briefly).
    pub(crate) fn is_rtt(&self) -> bool {
        matches!(self.stream, Backing::Rtt { .. })
    }
}

impl Drop for ConsoleSession {
    fn drop(&mut self) {
        // en: The stream first: the probe stops answering the mailbox when it closes, and a
        // dmseq target then knows at once that nobody reads (it does not wait on a host that is
        // leaving). ja: 先にストリームを閉じる(probe は郵便受けに答えるのをやめ、target はすぐ知る)。
        if let Backing::Stream(s) = &self.stream {
            let _ = s.close(&mut self.probe);
        }
        if let Some((wire, conn)) = self.attached {
            let _ = detach(&mut self.probe, wire, conn);
        }
        let _ = self.probe.end();
    }
}

// ---- other commands on an OEP probe ----

/// What an attached command gets.
pub(crate) struct Attached<'a> {
    pub(crate) t: OepDtm<'a>,
    pub(crate) chip_id: Option<u32>,
    pub(crate) family: Option<String>,
    /// The attach found a connection already there (another client's).
    pub(crate) existing: bool,
    /// Where the hart stood when the attach halted it, if it did.
    pub(crate) halted_at: Option<u32>,
    /// The hart `--core` names: 0 through the probe's ops, another over raw DMI.
    pub(crate) core: u32,
}

/// en: Connect, open a session, attach at the place `choose_place` picks (halting when asked),
/// run `f`, then detach and end on every path. `family` is the chip id's DB family, checked
/// against `--chip`.
/// ja: 接続して session を開き、`choose_place` の場所に attach し(指定があれば止めて)、`f` を
/// 走らせ、どの経路でも detach と end をする。
pub(crate) fn with_attached(
    cli: &Cli,
    cmd: &str,
    a: &OepAddr,
    halt: bool,
    f: impl FnOnce(&mut Attached<'_>) -> ExitCode,
) -> ExitCode {
    // `--connect-under-reset`: hold the port's NRST line through the attach (its label).
    with_attached_reset(cli, cmd, a, halt, cli.connect_under_reset, f)
}

/// en: The port an address names among the probe's named ports (ASCII case aside), or its one
/// named port when the address names none (a serial port as it is). ja: アドレスの口、または唯一の口。
fn port_of(ports: &[String], a: &OepAddr) -> Option<String> {
    match a.port() {
        Some(name) => ports.iter().find(|p| p.eq_ignore_ascii_case(name)).cloned(),
        None => match ports {
            [one] => Some(one.clone()),
            _ => None,
        },
    }
}

/// en: The fixture UART's (rx, tx) channels from the port's labels `<port>.rx` / `<port>.tx`
/// (the port as for a target). A port with `rx` alone is received only (the target's RX not
/// wired). ja: UART の rx / tx の channel。rx だけなら受信だけ。
fn uart_pins(p: &mut Probe, a: &OepAddr) -> Option<(u16, Option<u16>)> {
    use ch32rv_oep::config::{find_line, labels, ports_named};
    if PINS.get().is_some() {
        let rx = pin_channel(p, "rx").ok()??;
        return Some((rx, pin_channel(p, "tx").ok().flatten()));
    }
    let labels = labels(p).ok()?;
    let port = port_of(&ports_named(&labels), a)?;
    let line = |name| find_line(&labels, &port, name);
    line("rx").map(|rx| (rx, line("tx")))
}

/// How long the NRST line is held low on an attach under reset (the host's own value).
const NRST_HOLD_MS: u16 = 20;

/// en: The port's NRST line by the label convention (host guide §5.3): `<port>.nrst`.
/// ja: 口の NRST の線(ラベル `<port>.nrst`)。
fn nrst_line(p: &mut Probe, a: &OepAddr) -> Result<u16, String> {
    use ch32rv_oep::config::{find_line, labels, ports_named};
    if PINS.get().is_some() {
        return pin_channel(p, "nrst")?
            .ok_or_else(|| "--pins: give nrst=<pin> for an attach under reset".to_owned());
    }
    let labels = labels(p).map_err(|e| e.to_string())?;
    let ports = ports_named(&labels);
    let Some(port) = port_of(&ports, a) else {
        return Err(if ports.is_empty() {
            format!("the probe names no ports: {NO_PORTS_HINT}")
        } else {
            format!(
                "name the port (`oep://<probe>/<port>`) to find its NRST line (ports: {})",
                ports.join(", ")
            )
        });
    };
    find_line(&labels, &port, "nrst").ok_or_else(|| {
        format!("no NRST line for port `{port}`: set a label `{port}.nrst` on its channel")
    })
}

/// en: The hold a `gdb` session keeps on its probe for as long as it runs, so that no other
/// command attaches meanwhile: the broker lends one connection to all its clients, and another
/// command's halt, resume or flash write between the session's Debug Module steps broke it (a
/// second `arduino-cli debug` while the first one's server was still up: cmderr 4 in the middle
/// of a flash breakpoint's page write, 2026-11-30). A command (the other gdb included) is refused
/// at once, naming the session; a monitor's console does not attach and keeps streaming. Other
/// commands hold it too while they run, so a gdb waits for them (`--lock-timeout`).
/// ja: `gdb` の session が走っている間 probe に持つ hold。ブローカーは 1 本の接続を全 client に貸す
/// ので、別のコマンドの halt / resume / flash 書き込みが session の Debug Module の手順の間に入ると
/// 壊れた(1 回目の `arduino-cli debug` の server が残ったまま 2 回目を始め、flash breakpoint の page
/// 書き込みの途中で cmderr 4)。ほかのコマンド(別の gdb も)はすぐ断り、session を名指す。monitor の
/// console は attach しないので流れ続ける。ほかのコマンドも走る間は持つので、gdb はそれを待つ。
pub(crate) struct TargetHold {
    _lock: ch32rv_usb::DeviceLock,
    marker: Option<std::path::PathBuf>,
}

impl Drop for TargetHold {
    fn drop(&mut self) {
        if let Some(m) = self.marker.take() {
            let _ = std::fs::remove_file(m);
        }
    }
}

/// The probe a hold is keyed by: its unit id, or its broker's key (a WCH-Link, a serial port).
fn hold_key(a: &OepAddr) -> String {
    let probe = match a {
        OepAddr::Named { place, .. } => place.unit.to_ascii_lowercase(),
        _ => a.broker_target().map(|t| t.key()).unwrap_or_default(),
    };
    format!("target-{probe}")
}

/// en: Why nothing else may attach while a gdb session runs, naming its pid.
/// ja: gdb の session が走っている間、ほかが attach できない理由(pid を名指す)。
pub(crate) fn gdb_busy_text(pid: &str) -> String {
    format!(
        "a gdb session (ch32rv pid {pid}) is debugging the target on this probe; nothing else may attach while it runs"
    )
}

/// en: The pid of the gdb session holding the probe's target, if one does (its mark, and the
/// hold still taken: a mark left by a session that died is no hold).
/// ja: probe の target を持つ gdb の session の pid(印があり、hold がまだ取られているとき)。
pub(crate) fn gdb_holder(a: &OepAddr) -> Option<String> {
    let key = hold_key(a);
    let pid = std::fs::read_to_string(ch32rv_usb::runtime_dir().join(format!("{key}.gdb"))).ok()?;
    match ch32rv_usb::DeviceLock::acquire(&key, Duration::ZERO) {
        Ok(_free) => None,
        Err(_) => Some(pid.trim().to_owned()),
    }
}

/// en: Take the probe's hold for `cmd`: a `gdb` marks it as its own (its pid) for the others to
/// name. Refused at once while a gdb session holds it; otherwise waited for up to `--lock-timeout`.
/// ja: `cmd` の hold を取る。gdb は自分の印(pid)を置く。gdb が持っていればすぐ断り、ほかは待つ。
pub(crate) fn take_hold(cli: &Cli, cmd: &str, a: &OepAddr) -> Result<TargetHold, ExitCode> {
    let key = hold_key(a);
    let marker = ch32rv_usb::runtime_dir().join(format!("{key}.gdb"));
    let busy = |pid: &str| {
        fail(
            cli,
            cmd,
            ErrorKind::DeviceBusy,
            gdb_busy_text(pid),
            Some(
                "end that debug session first (quit GDB, or stop the debugger in the IDE); a monitor (any source but rtt) can stay open",
            ),
        )
    };
    let lock = match ch32rv_usb::DeviceLock::acquire(&key, Duration::ZERO) {
        Ok(l) => l,
        Err(_) => {
            if let Ok(pid) = std::fs::read_to_string(&marker) {
                return Err(busy(pid.trim()));
            }
            ch32rv_usb::DeviceLock::acquire(&key, lock_wait()).map_err(|e| {
                // A gdb that took it meanwhile is named; anything else is a plain busy.
                if let Ok(pid) = std::fs::read_to_string(&marker) {
                    return busy(pid.trim());
                }
                fail(
                    cli,
                    cmd,
                    ErrorKind::DeviceBusy,
                    e.to_string(),
                    Some("another ch32rv command is using the target on this probe; wait for it, or raise --lock-timeout"),
                )
            })?
        }
    };
    let marker = (cmd == "gdb")
        .then(|| {
            std::fs::write(&marker, std::process::id().to_string())
                .ok()
                .map(|()| marker)
        })
        .flatten();
    Ok(TargetHold {
        _lock: lock,
        marker,
    })
}

/// [`with_attached`], optionally holding the port's NRST line through the attach (`under_reset`).
pub(crate) fn with_attached_reset(
    cli: &Cli,
    cmd: &str,
    a: &OepAddr,
    halt: bool,
    under_reset: bool,
    f: impl FnOnce(&mut Attached<'_>) -> ExitCode,
) -> ExitCode {
    let _hold = match take_hold(cli, cmd, a) {
        Ok(h) => h,
        Err(c) => return c,
    };
    let mut p = match connect(cli, cmd, a) {
        Ok(p) => p,
        Err(c) => return c,
    };
    let serial = a.raw_serial() && single_serial(&mut p);
    if let Err(c) = open_session(cli, cmd, &mut p, serial) {
        return c;
    }
    let r = (|| {
        let place = match choose_place(&mut p, a, cli.chip.as_deref()) {
            Ok(v) => v,
            Err(e) => return fail(cli, cmd, e.kind, e.msg, None),
        };
        let wire = place.wire;
        let mut options = place.options(halt, None);
        if under_reset {
            match nrst_line(&mut p, a) {
                Ok(ch) => options.reset = Some((ch, NRST_HOLD_MS)),
                Err(m) => {
                    return fail(
                        cli,
                        cmd,
                        ErrorKind::CapabilityUnsupported,
                        m,
                        Some(NRST_HINT),
                    );
                }
            }
        }
        let (at, next) = if under_reset {
            (attach_under_reset_retrying(&mut p, wire, options), None)
        } else if let Some(deadline) = crate::session::attach_wait_deadline() {
            (attach_waiting(&mut p, wire, options, deadline), None)
        } else {
            (attach_at(&mut p, wire, options), Some(CATCH_HINT))
        };
        let at = match at {
            Ok(a) => a,
            Err(e) => return attach_fail(cli, cmd, e, wire, next),
        };
        let r = match OepDtm::new(&mut p, at.connection) {
            Ok(mut t) => {
                // en: An attach that gave no id (a CH32V103: no WCH id register in its debug
                // module) is completed from memory, where the DB says parts keep it.
                // ja: ID を返さない attach(CH32V103)は、DB の番地のメモリから補う。
                let chip_id = at.wch_chip_id.or_else(|| {
                    let mut halted = at.halted.is_some();
                    let id = ch32rv_target::Db::builtin().chip_id_from_memory(|addr| {
                        read_words_halting(&mut t, &mut halted, addr, 1)
                            .ok()
                            .and_then(|w| w.first().copied())
                    });
                    if halted && at.halted.is_none() {
                        resume_after(&mut t);
                    }
                    id
                });
                let family = match check_family_text(chip_id, cli.chip.as_deref()) {
                    Ok(f) => f,
                    Err(m) => {
                        let _ = detach(&mut p, wire, at.connection);
                        return fail(cli, cmd, ErrorKind::TargetAmbiguous, m, None);
                    }
                };
                let mut x = Attached {
                    t,
                    chip_id,
                    family,
                    existing: at.existing,
                    halted_at: at.halted,
                    core: cli.core,
                };
                // en: A target the address names (`<family>-<unique id hex>`, host guide §5.3) is
                // checked on this connection before anything else is done to it.
                // ja: アドレスが名指す target を、何かをする前にこの接続で確かめる。
                match a.target().map(|want| (want, target_name(&mut x))) {
                    Some((want, Some(name))) if !name.eq_ignore_ascii_case(want) => fail(
                        cli,
                        cmd,
                        ErrorKind::TargetAmbiguous,
                        format!("the target here is {name}, not {want}"),
                        None,
                    ),
                    Some((want, None)) => fail(
                        cli,
                        cmd,
                        ErrorKind::TargetNoResponse,
                        format!("cannot read the target's unique id to check that it is {want}"),
                        None,
                    ),
                    _ => f(&mut x),
                }
            }
            Err(e) => oep_fail(cli, cmd, e),
        };
        let _ = detach(&mut p, wire, at.connection);
        r
    })();
    let _ = p.end();
    r
}

/// en: `gdb` on an OEP probe, or on a WCH-Link through its broker (docs/cli.ja.md §4.6): attach
/// without halting, wait for GDB, halt when it connects, serve it, then take out any flash
/// breakpoint, resume and detach. A connection another client holds (a monitor) is shared, so the
/// console keeps streaming while GDB has the target stopped or running.
/// ja: OEP の probe、またはブローカー経由の WCH-Link での `gdb`。止めずに attach し、GDB を待ち、
/// つながったら止めて相手をし、最後に flash の breakpoint を外して走らせ、detach する。他の client
/// (monitor)の接続は共有するので、GDB の間も console は流れ続ける。
pub(crate) fn gdb(cli: &Cli, args: &crate::args::GdbArgs, a: &OepAddr) -> ExitCode {
    const CMD: &str = "gdb";
    with_attached(cli, CMD, a, false, |x| {
        if let Err(m) = other_hart_here(x) {
            return fail(cli, CMD, ErrorKind::CapabilityUnsupported, m, None);
        }
        let profile = x
            .family
            .as_deref()
            .and_then(ch32rv_flash::flash_controller_profile_for);
        let corrupts = x
            .family
            .as_deref()
            .and_then(crate::session::family_attach_corrupts);
        // en: Behind a WCH-Link broker the attach is the Link's AttachChip, which overwrites s1 on
        // CH32V103 and s0 on CH32V205: restart the program so it sets its registers again (as the direct gdb does).
        // A connection already there was attached before, and is left as it is.
        // ja: WCH-Link のブローカーの裏では attach が AttachChip で、CH32V103 では s1 を上書きする。
        // 直接の gdb と同じく program を起動し直す。既にあった接続はそのまま。
        if matches!(a, OepAddr::Wch(_)) && !x.existing && corrupts.is_some() {
            let _ = x.t.reset(ResetMode::Run);
            std::thread::sleep(Duration::from_millis(50));
            eprintln!(
                "gdb: reset after attach (this core's attach corrupts a register; the target restarted)"
            );
        }
        let stream = match crate::cmd_gdb::listen(cli, args) {
            Ok(s) => s,
            Err(c) => return c,
        };
        if args.reset_halt {
            let held = if x.core == 1 {
                crate::h417::hold_core1_at_start(&mut x.t).map(|_| ())
            } else {
                x.t.reset(ResetMode::HaltAtReset)
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            };
            if let Err(e) = held {
                return fail(
                    cli,
                    CMD,
                    ErrorKind::AttachFailed,
                    format!("--reset-halt: {e}"),
                    None,
                );
            }
        }
        let flash = profile
            .filter(|p| p.gdb_breakpoints)
            .map(|p| (p.page_size, p.mode));
        // en: `load` (vFlash) and the `monitor` commands: the reset and the loader the `flash`
        // command uses, over the same connection. ja: `load` と `monitor`(flash と同じ reset と loader)。
        let host = GdbHost {
            plan: x
                .family
                .as_deref()
                .and_then(ch32rv_flash::loader::plan_for_family),
            family: x.family.clone(),
            no_flash: args.no_flash,
        };
        let map = ch32rv_debug::FlashMap {
            size: part_of(cli, x.chip_id)
                .geometry
                .map_or(GDB_UNKNOWN_FLASH, |(f, _)| f),
            block: host.plan.map_or(256, |p| p.page),
        };
        let family = x.family.clone();
        let record = ch32rv_usb::runtime_dir().join(format!("{}.flashbp", hold_key(a)));
        if x.core == 0 {
            return serve_gdb(
                cli,
                &mut x.t,
                flash,
                Box::new(host),
                map,
                family.as_deref(),
                record,
                stream,
            );
        }
        let mut c1 = crate::h417::Core1::new(&mut x.t);
        match c1.awake() {
            Ok(true) => {}
            // en: Nothing to halt yet: start the program over, held at core 1's first instruction.
            // ja: まだ止められない。program を最初から始め、core 1 の最初の命令で止める。
            Ok(false) => {
                eprintln!(
                    "gdb: core 1 (V5F) sleeps; resetting to hold it at its first instruction"
                );
                if let Err(e) = crate::h417::hold_core1_at_start(c1.probe()) {
                    return fail(
                        cli,
                        CMD,
                        ErrorKind::AttachFailed,
                        format!("--core 1: {e}"),
                        None,
                    );
                }
            }
            Err(e) => {
                return fail(
                    cli,
                    CMD,
                    ErrorKind::AttachFailed,
                    format!("--core 1: {e}"),
                    None,
                );
            }
        }
        serve_gdb(
            cli,
            c1,
            flash,
            Box::new(GdbHost1 { host, start: None }),
            map,
            family.as_deref(),
            record,
            stream,
        )
    })
}

/// Halt the hart `dtm` reaches, serve GDB on it, and let it run at the end.
#[allow(clippy::too_many_arguments)]
fn serve_gdb<T: ch32rv_dmi::DtmAccess>(
    cli: &Cli,
    dtm: T,
    flash: Option<(u32, ch32rv_dmi::FlashProgMode)>,
    host: Box<dyn ch32rv_debug::Host<T>>,
    map: ch32rv_debug::FlashMap,
    family: Option<&str>,
    record: std::path::PathBuf,
    stream: crate::cmd_gdb::Peer,
) -> ExitCode {
    let mut target = match ch32rv_debug::Ch32Target::new(dtm, flash) {
        Ok(t) => {
            let (t, back) = t.with_flash_record(record);
            if back > 0 {
                eprintln!(
                    "note: took breakpoints out of {back} flash page(s) that a killed debugger had left (they outlast a reset and stop the program)"
                );
            }
            t.with_host(host, map)
                .code_in_ram(family == Some("CH32H417"))
                .watchpoints(family.is_some_and(ch32rv_debug::data_triggers_fire))
        }
        Err(e) => {
            return fail(
                cli,
                "gdb",
                ErrorKind::AttachFailed,
                format!("halt for gdb failed: {e}"),
                None,
            );
        }
    };
    let code = crate::cmd_gdb::run_session(cli, &mut target, stream);
    // The direct path's detach resumes the core; an OEP detach leaves it as it is.
    let _ = target.resume_if_halted();
    code
}

/// en: [`GdbHost`] for a CH32H417's core 1: the flash is written through core 0, and a reset ends
/// with core 1 held at its first instruction. ja: H417 の core 1 用。書き込みは core 0 越し、reset は
/// core 1 を最初の命令で止めて終わる。
struct GdbHost1 {
    host: GdbHost,
    start: Option<u32>,
}

impl<'b> ch32rv_debug::Host<crate::h417::Core1<'_, 'b>> for GdbHost1 {
    fn reset_halt(&mut self, dtm: &mut crate::h417::Core1<'_, 'b>) -> Result<(), String> {
        self.start = Some(crate::h417::hold_core1_at_start(dtm.probe())?);
        Ok(())
    }

    fn start(&self) -> Option<u32> {
        self.start
    }

    fn program(
        &mut self,
        dtm: &mut crate::h417::Core1<'_, 'b>,
        segments: &[(u32, Vec<u8>)],
    ) -> Result<(), String> {
        self.host.write(dtm.probe(), segments)?;
        self.reset_halt(dtm)
    }
}

/// en: The code flash GDB's memory map shows when the DB does not say the part's (the largest).
/// ja: DB が型番の flash を言わないときに GDB の memory map に出す大きさ(最大)。
const GDB_UNKNOWN_FLASH: u32 = 0x10_0000;

/// en: The gdb server's reset and code-flash write ([`ch32rv_debug::Host`]): the probe's reset,
/// and the RAM loader the `flash` command uses (after a reset-halt, so a running watchdog cannot
/// reset the part mid-write; the loader verifies).
/// ja: gdb server の reset と code flash の書き込み。probe の reset と、`flash` と同じ RAM loader。
struct GdbHost {
    plan: Option<ch32rv_flash::loader::LoaderPlan>,
    family: Option<String>,
    no_flash: bool,
}

impl ch32rv_debug::Host<&mut OepDtm<'_>> for GdbHost {
    fn reset_halt(&mut self, dtm: &mut &mut OepDtm<'_>) -> Result<(), String> {
        dtm.reset(ResetMode::HaltAtReset)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn program(
        &mut self,
        dtm: &mut &mut OepDtm<'_>,
        segments: &[(u32, Vec<u8>)],
    ) -> Result<(), String> {
        self.write(dtm, segments)
    }
}

impl GdbHost {
    fn write(&mut self, dtm: &mut OepDtm<'_>, segments: &[(u32, Vec<u8>)]) -> Result<(), String> {
        if self.no_flash {
            return Err("--no-flash: load is refused".to_owned());
        }
        let Some(plan) = self.plan else {
            return Err("the device DB has no loader plan for this chip".to_owned());
        };
        let segs: Vec<ch32rv_flash::Segment> = segments
            .iter()
            .map(|(addr, data)| ch32rv_flash::Segment {
                addr: *addr,
                data: data.clone(),
            })
            .collect();
        dtm.reset(ResetMode::HaltAtReset)
            .map_err(|e| format!("reset-halt: {e}"))?;
        // Core 1 halted for the write, as `flash` does; the reset after it puts it back to sleep.
        let parked = self.family.as_deref() == Some("CH32H417") && park_v5f(dtm);
        if let Some(family) = &self.family {
            crate::cmd_target::stop_dma(dtm, family);
        }
        let r = ch32rv_flash::loader::program(dtm, plan, &segs, &mut |_, _| {})
            .map(|_| ())
            .map_err(|e| e.to_string());
        if parked {
            dtm.reset(ResetMode::HaltAtReset)
                .map_err(|e| format!("reset-halt after the write: {e}"))?;
        }
        r
    }
}

/// The DB SKU of a chip id (flash / SRAM sizes).
/// en: What the DB says of the chip: its part (the one SKU, or the `--chip` one among parts that
/// share the id), the candidates when it stays ambiguous, and the flash / SRAM bytes, which the
/// candidates share (a temperature grade, CH32V006K8U6/U7).
/// ja: DB から見た chip。型番(1 つ、または ID を共有する中の `--chip`)、決まらないときの候補、
/// 候補が共有する flash / SRAM のバイト数。
struct DbPart {
    sku: Option<ch32rv_target::SkuRecord>,
    candidates: Vec<String>,
    geometry: Option<(u32, u32)>,
}

fn part_of(cli: &Cli, chip_id: Option<u32>) -> DbPart {
    let db = ch32rv_target::Db::builtin();
    let Some(id) = chip_id else {
        return DbPart {
            sku: None,
            candidates: Vec::new(),
            geometry: None,
        };
    };
    let r = db.resolve_with_chip(id, cli.chip.as_deref());
    DbPart {
        sku: match &r {
            ch32rv_target::Resolution::Sku(s) => Some((*s).clone()),
            _ => None,
        },
        candidates: match &r {
            ch32rv_target::Resolution::Family(_, c) => c.iter().map(|s| s.sku.clone()).collect(),
            _ => Vec::new(),
        },
        geometry: r.geometry(),
    }
}

/// `reset` on an OEP probe: run (confirmed with `--confirm-run`) or halt at reset.
pub(crate) fn reset(cli: &Cli, args: &crate::args::ResetArgs, a: &OepAddr) -> ExitCode {
    const CMD: &str = "reset";
    if args.dm {
        return fail(
            cli,
            CMD,
            ErrorKind::CapabilityUnsupported,
            "--dm is a WCH-Link operation; an OEP probe resets the target",
            None,
        );
    }
    with_attached(cli, CMD, a, false, |x| {
        let mode = if args.halt {
            ResetMode::HaltAtReset
        } else if args.confirm_run.is_some() {
            ResetMode::RunVerified
        } else {
            ResetMode::Run
        };
        // Breakpoints a killed debugger left outlast the reset; only a halted hart shows them.
        if ch32rv_dmi::DebugModule::new(&mut x.t).halt().is_ok() {
            crate::cmd_flash::clear_left_triggers(&mut x.t);
        }
        let (ok, pc) = match x.t.reset(mode) {
            Ok(r) => (
                mode != ResetMode::RunVerified
                    || args.confirm_run != Some(ch32rv_contract::policy::ConfirmRunMode::Pc)
                    || !crate::cmd_flash::stays_at_reset_vector(&mut x.t),
                r.pc,
            ),
            Err(ch32rv_dmi::DmiError::NotReached(_)) if mode == ResetMode::RunVerified => {
                (false, 0)
            }
            Err(e) => {
                return fail(
                    cli,
                    CMD,
                    ErrorKind::TransferFailed,
                    format!("reset: {e}"),
                    None,
                );
            }
        };
        let running = (mode == ResetMode::RunVerified).then_some(ok);
        if cli.json {
            let mut env = if running == Some(false) {
                ResultEnvelope::failure(
                    CMD,
                    ErrorKind::NotRunningAfterWrite,
                    "target not running after reset",
                )
            } else {
                ResultEnvelope::success(CMD)
            };
            env.result = Some(serde_json::json!({
                "mode": if args.halt { "halt" } else { "run" },
                "running": running,
                "pc": format!("0x{pc:08x}"),
            }));
            crate::print_envelope(&env)
        } else if running == Some(false) {
            eprintln!("ch32rv: error[not-running-after-write]: target not running after reset");
            ErrorKind::NotRunningAfterWrite.exit_code().into()
        } else {
            println!(
                "{}",
                if args.halt {
                    "reset and halted"
                } else {
                    "reset, running"
                }
            );
            ExitCode::SUCCESS
        }
    })
}

/// Resume a hart this command halted (the CH32 rule: re-issued while dpc has not moved).
fn resume_after(t: &mut OepDtm<'_>) {
    let _ = ch32rv_dmi::resume_ch32(t, |t| {
        ch32rv_dmi::DebugModule::new(t).read_reg(ch32rv_dmi::RegName::Pc)
    });
}

/// The part of an attached target, or its family when the id leaves several.
fn part_label(cli: &Cli, x: &Attached<'_>) -> String {
    x.chip_id
        .and_then(|id| {
            crate::cmd_target::flashed_part(&ch32rv_target::Db::builtin(), id, cli.chip.as_deref())
        })
        .map(|p| p.sku)
        .or_else(|| x.family.clone())
        .unwrap_or_else(|| "unknown".to_owned())
}

/// `verify` on an OEP probe: read the image's ranges back and compare.
pub(crate) fn verify(
    cli: &Cli,
    args: &crate::args::VerifyArgs,
    bytes: &[u8],
    a: &OepAddr,
) -> ExitCode {
    const CMD: &str = "verify";
    let bin_offset = match &args.at {
        Some(s) => match parse::u32_addr(s) {
            Ok(a) => Some(a),
            Err(m) => return fail(cli, CMD, ErrorKind::Usage, m, None),
        },
        None => None,
    };
    let image = match crate::cmd_flash::parse_image(
        bytes,
        args.format,
        &args.file,
        bin_offset,
        ch32rv_flash::CODE_FLASH_START,
    ) {
        Ok(i) => i,
        Err(e) => return fail(cli, CMD, ErrorKind::Usage, e.to_string(), None),
    };
    with_attached(cli, CMD, a, true, |x| {
        let in_flash = image
            .segments
            .iter()
            .any(|s| crate::cmd_flash::touches_code_flash(s.addr, s.data.len() as u32));
        if in_flash && x.read_protected() {
            resume_after(&mut x.t);
            let part = part_label(cli, x);
            return crate::cmd_flash::protected_read_refusal(cli, CMD, &part);
        }
        let mut first_bad = None;
        for seg in &image.segments {
            let (lo, hi) = (
                seg.addr & !3,
                (seg.addr + seg.data.len() as u32).div_ceil(4) * 4,
            );
            let got = match x.read_words_any(lo, ((hi - lo) / 4) as usize) {
                Ok(w) => w.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<u8>>(),
                Err(e) => {
                    resume_after(&mut x.t);
                    return fail(
                        cli,
                        CMD,
                        ErrorKind::TransferFailed,
                        format!("read: {e}"),
                        None,
                    );
                }
            };
            let off = (seg.addr - lo) as usize;
            if let Some(i) = (0..seg.data.len()).find(|&i| got[off + i] != seg.data[i]) {
                first_bad = Some(seg.addr + i as u32);
                break;
            }
        }
        resume_after(&mut x.t);
        match first_bad {
            Some(at) => fail(
                cli,
                CMD,
                ErrorKind::VerifyMismatch,
                format!("mismatch at {at:#010x}"),
                None,
            ),
            None if cli.json => {
                let mut env = ResultEnvelope::success(CMD);
                env.result =
                    Some(serde_json::json!({ "bytes": image.total_len(), "verified": true }));
                crate::print_envelope(&env)
            }
            None => {
                println!("verify: OK ({} bytes match)", image.total_len());
                ExitCode::SUCCESS
            }
        }
    })
}

/// `read` on an OEP probe: `--range` / `--region`, dumped or blank-checked.
pub(crate) fn read(cli: &Cli, args: &crate::args::ReadArgs, a: &OepAddr) -> ExitCode {
    const CMD: &str = "read";
    // en: Another hart is read over raw DMI with core 0 left running (a raw DMI write while the
    // probe holds core 0 halted makes it drop the registers it kept).
    // ja: 別の hart は core 0 を走らせたまま生の DMI で読む。
    with_attached(cli, CMD, a, cli.core == 0, |x| {
        if let Err(m) = other_hart_here(x) {
            return fail(cli, CMD, ErrorKind::CapabilityUnsupported, m, None);
        }
        let (flash, sram) = part_of(cli, x.chip_id).geometry.unwrap_or((0, 0));
        let option_base = x
            .family
            .as_deref()
            .and_then(ch32rv_target::option_bytes_layout)
            .map(|l| l.base);
        let ram_base = crate::parse::ram_base(x.family.as_deref());
        let (start, len) =
            match crate::cmd_dbg::resolve_range(args, flash, sram, option_base, ram_base) {
                Ok(v) => v,
                Err(m) => {
                    resume_after(&mut x.t);
                    return fail(cli, CMD, ErrorKind::Usage, m, None);
                }
            };
        if crate::cmd_flash::touches_code_flash(start, len) && x.read_protected() {
            resume_after(&mut x.t);
            let part = part_label(cli, x);
            return crate::cmd_flash::protected_read_refusal(cli, CMD, &part);
        }
        let lo = start & !3;
        let words = (start + len - lo).div_ceil(4) as usize;
        let data = match x.read_words_any(lo, words) {
            Ok(w) => {
                let b: Vec<u8> = w.iter().flat_map(|w| w.to_le_bytes()).collect();
                b[(start - lo) as usize..(start - lo + len) as usize].to_vec()
            }
            Err(e) => {
                resume_after(&mut x.t);
                return fail(
                    cli,
                    CMD,
                    ErrorKind::TransferFailed,
                    format!("read: {e}"),
                    None,
                );
            }
        };
        resume_after(&mut x.t);
        if args.blank_check {
            let db_family = x.chip_id.and_then(|id| {
                match ch32rv_target::Db::builtin().resolve_by_chip_id(id) {
                    ch32rv_target::Resolution::Sku(s) => Some(s.family.clone()),
                    ch32rv_target::Resolution::Family(fam, _) => Some(fam),
                    ch32rv_target::Resolution::Unknown => None,
                }
            });
            let blank = crate::cmd_dbg::is_blank(&data, start, db_family.as_deref());
            if cli.json {
                let mut env = if blank {
                    ResultEnvelope::success(CMD)
                } else {
                    ResultEnvelope::failure(CMD, ErrorKind::BlankCheckFailed, "region is not blank")
                };
                env.result = Some(serde_json::json!({
                    "addr": format!("0x{start:08x}"), "len": len, "blank": blank,
                }));
                return crate::print_envelope(&env);
            }
            println!(
                "blank check 0x{start:08x}+{len}: {}",
                if blank { "BLANK" } else { "NOT BLANK" }
            );
            return if blank {
                ExitCode::SUCCESS
            } else {
                ErrorKind::BlankCheckFailed.exit_code().into()
            };
        }
        crate::cmd_dbg::output_data(cli, CMD, args, start, &data, Vec::new())
    })
}

/// en: `write` on an OEP probe: whole words to RAM / peripheral / core addresses through the Debug
/// Module. RAM is read back to verify; a peripheral or core register is not (key registers read
/// as zero, status bits move), so `verified` is null there. Flash, the system area and the option block need the FLASH
/// controller's sequences, which on an OEP probe only `flash` / `erase` drive, so they are refused.
/// ja: OEP の probe での `write`。RAM・peripheral・core の番地へ Debug Module で word 単位に書き、
/// RAM は読み戻して検証し、peripheral・core は検証しない(key レジスタは 0 を返し、status は動く)。flash・system・option は FLASH controller の手順が要り、OEP では `flash` /
/// `erase` だけが回すので断る。
pub(crate) fn write(cli: &Cli, addr: u32, bytes: &[u8], a: &OepAddr) -> ExitCode {
    const CMD: &str = "write";
    if addr < 0x2000_0000 {
        return fail(
            cli,
            CMD,
            ErrorKind::CapabilityUnsupported,
            format!(
                "0x{addr:08x} is flash / system / option space; an OEP probe writes it only through `flash` or `erase`"
            ),
            None,
        );
    }
    if !addr.is_multiple_of(4) || !bytes.len().is_multiple_of(4) {
        return fail(
            cli,
            CMD,
            ErrorKind::Usage,
            "an OEP probe writes whole words: the address and length must be multiples of 4",
            None,
        );
    }
    let words: Vec<u32> = bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| u32::from_le_bytes(*c))
        .collect();
    let len = bytes.len();
    let check = addr < 0x4000_0000;
    with_attached(cli, CMD, a, true, |x| {
        let result = x.write_words_any(addr, &words).and_then(|()| {
            if check {
                x.read_words_any(addr, words.len())
            } else {
                Ok(words.clone())
            }
        });
        resume_after(&mut x.t);
        match result {
            Ok(back) if back == words => {}
            Ok(_) => {
                return fail(
                    cli,
                    CMD,
                    ErrorKind::VerifyMismatch,
                    format!("write to 0x{addr:08x} did not verify (readback differs)"),
                    None,
                );
            }
            Err(e) => {
                return fail(
                    cli,
                    CMD,
                    ErrorKind::TransferFailed,
                    format!("write failed: {e}"),
                    None,
                );
            }
        }
        if cli.json {
            let mut env = ResultEnvelope::success(CMD);
            env.result = Some(serde_json::json!({
                "addr": format!("0x{addr:08x}"),
                "len": len,
                "region": "memory",
                "verified": check.then_some(true),
            }));
            crate::print_envelope(&env)
        } else {
            println!(
                "wrote {len} byte(s) to 0x{addr:08x} (memory) - {}",
                if check {
                    "verified"
                } else {
                    "not read back (register)"
                }
            );
            ExitCode::SUCCESS
        }
    })
}

/// `target info` on an OEP probe: what the chip id says, without halting the target.
/// en: The chip's 64-bit unique ID from the ESIG (`0x1FFF_F7E8`, two words), in the form the
/// WCH-Link path prints from ChipInfo: each word read little-endian, then the two in hex
/// (`cd ab f9 1f 48 bc 0e 88` -> `1ff9abcd880ebc48`, matched on CH32X035C8T6). Read without
/// halting where the probe can; otherwise halted for the read and resumed if it was running.
/// `None` when unreadable or erased-looking. A test harness matches DUTs by it, and a WCH-Link
/// behind its broker answers `target info` through this path (ArduinoCore-CH32RV, 2026-10-15).
/// ja: ESIG の 64 bit の UID(WCH-Link の ChipInfo と同じ表記)。止めずに読めなければ一瞬止めて読む。
/// en: `count` words at `addr`; a target that does not answer a read while it runs is halted
/// (`halted` then turns true) and read again. The caller resumes a hart it found running.
/// ja: 走ったままで読めなければ止めて読み直す(`halted` が true になる)。再開は呼び手。
fn read_words_halting(
    t: &mut OepDtm<'_>,
    halted: &mut bool,
    addr: u32,
    count: usize,
) -> Result<Vec<u32>, String> {
    match t.read_words(addr, count) {
        Ok(w) => Ok(w),
        Err(_) if !*halted => {
            t.halt().map_err(|e| format!("halt for the read: {e}"))?;
            *halted = true;
            t.read_words(addr, count).map_err(|e| e.to_string())
        }
        Err(e) => Err(e.to_string()),
    }
}

fn read_uid(x: &mut Attached<'_>) -> Option<String> {
    read_uid_why(x).ok()
}

/// en: [`read_uid`], or why there is none (for `target info`'s warning `uid-unavailable`).
/// ja: UID、無ければその理由。
fn read_uid_why(x: &mut Attached<'_>) -> Result<String, String> {
    // Most families keep it at 0x1FFFF7E8; CH32M030 at 0x1FFFF3A8 (ch32-device-data esig).
    let at = x
        .family
        .as_deref()
        .and_then(ch32rv_target::uid_addr)
        .unwrap_or(0x1FFF_F7E8);
    let mut halted = x.halted_at.is_some();
    let words = read_words_halting(&mut x.t, &mut halted, at, 2);
    if halted && x.halted_at.is_none() {
        resume_after(&mut x.t);
    }
    // en: A CH32H417 running a V5F build (the sketch on core 1, core 0 waiting in wfi) answers no
    // memory access through core 0 (cmderr 3, 2026-11-13); core 1 reads it.
    // ja: V5F のビルドが走る H417 は core 0 からメモリを読めない(cmderr 3)。core 1 で読む。
    let words = match words {
        Err(e0) if x.family.as_deref() == Some("CH32H417") => read_on_hart(&mut x.t, 1, at, 8)
            .map(|b| {
                let (words, _) = b.as_chunks::<4>();
                words.iter().map(|c| u32::from_le_bytes(*c)).collect()
            })
            .map_err(|e1| format!("{e0}; through core 1: {e1}")),
        w => w,
    };
    let words = words.map_err(|e| format!("reading the unique ID at 0x{at:08x} failed: {e}"))?;
    let [w0, w1] = words[..] else {
        return Err(format!(
            "reading the unique ID at 0x{at:08x} returned {} word(s)",
            words.len()
        ));
    };
    if (w0 == 0 && w1 == 0) || (w0 == u32::MAX && w1 == u32::MAX) {
        return Err(format!(
            "the unique ID at 0x{at:08x} reads 0x{w0:08x}{w1:08x}, not an ID"
        ));
    }
    Ok(format!("{w0:08x}{w1:08x}"))
}

/// en: The OEP transport addressing another hart through raw DMI (oep-if-debug §4: the probe's
/// high-level ops are hart 0's only; the host selects another hart inside its own dmi requests).
/// ja: 生の DMI で別の hart を相手にする OEP の transport(高水準の op は hart 0 だけ)。
/// en: Halt a CH32H417's core 1 (V5F) when it runs, before the loader runs on core 0; true when
/// it did. On a part whose code flash is empty (after `target protect off`), core 1 runs the
/// erased flash, and core 0's loader run never came back (run: timeout; core 0 took a load access
/// fault at 0x20000000 after the first erase). With core 1 halted the same run finished (bench
/// 2026-12-10, three writes in a row). Only a core 1 whose DMSTATUS says running is halted (one
/// in wfi counts as running); one unavailable or asleep after a reset is left alone (a halt
/// request to a V5F asleep after a reset left the debug pins unanswered until a power cycle;
/// see DebugModule::park_others). DMSTATUS reports the selected hart, so core 1 is selected
/// first. Best effort: a failure to read or halt it leaves things as they were. hartsel goes
/// back to core 0.
/// ja: H417 の core 1(V5F)が走っていれば、core 0 で loader を走らせる前に止める。code flash が
/// 空だと core 1 が消去済みの flash を実行し、core 0 の loader の run が戻らなかった(消去の後に
/// 0x20000000 で load access fault)。core 1 を止めると同じ run が終わった。眠っている core 1 には
/// 触らない。
fn park_v5f(t: &mut OepDtm<'_>) -> bool {
    let mut halted = false;
    // Right after a reset core 1 may not run yet: look again a few times.
    for _ in 0..5 {
        // DMSTATUS reports the selected hart: select core 1 first (dmactive, hartsel 1).
        if ch32rv_dmi::DtmAccess::dmi_write(t, 0x10, 0x0001_0001).is_err() {
            break;
        }
        let mut dm_t = OnHart::new(t, 1);
        let mut dm = ch32rv_dmi::DebugModule::new(&mut dm_t);
        if dm.is_running().unwrap_or(false) {
            halted = dm.halt().is_ok();
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let _ = ch32rv_dmi::DtmAccess::dmi_write(t, 0x10, 1);
    halted
}

pub(crate) struct OnHart<'a, 'b> {
    t: &'a mut OepDtm<'b>,
    hart: u32,
}

impl<'a, 'b> OnHart<'a, 'b> {
    pub(crate) fn new(t: &'a mut OepDtm<'b>, hart: u32) -> Self {
        OnHart { t, hart }
    }

    /// en: DATA0 / DATA1 as they stand (a running program's dmseq / DMDATA console keeps its frame
    /// there; an abstract command overwrites them). ja: 今の DATA0 / DATA1(console の frame)。
    pub(crate) fn keep_data(&mut self) -> Option<(u32, u32)> {
        use ch32rv_dmi::DtmAccess;
        Some((self.dmi_read(DM_DATA0).ok()?, self.dmi_read(DM_DATA1).ok()?))
    }

    /// Put back what [`Self::keep_data`] kept (DATA1 first: a DATA0 write may end a frame).
    pub(crate) fn restore_data(&mut self, kept: Option<(u32, u32)>) {
        use ch32rv_dmi::DtmAccess;
        if let Some((d0, d1)) = kept {
            let _ = self.dmi_write(DM_DATA1, d1);
            let _ = self.dmi_write(DM_DATA0, d0);
        }
    }
}

const DM_DATA0: u8 = 0x04;
const DM_DATA1: u8 = 0x05;

impl ch32rv_dmi::DtmAccess for OnHart<'_, '_> {
    fn selected_hart(&self) -> u32 {
        self.hart
    }
    fn hart_count(&self) -> Option<u32> {
        None
    }
    fn dmi_read(&mut self, addr: u8) -> Result<u32, ch32rv_dmi::DmiError> {
        ch32rv_dmi::DtmAccess::dmi_read(self.t, addr)
    }
    fn dmi_write(&mut self, addr: u8, value: u32) -> Result<(), ch32rv_dmi::DmiError> {
        ch32rv_dmi::DtmAccess::dmi_write(self.t, addr, value)
    }
    fn dmi_nop(&mut self) -> Result<(), ch32rv_dmi::DmiError> {
        Ok(())
    }
    fn dmi_sequence(
        &mut self,
        ops: &[ch32rv_dmi::DmiOp],
    ) -> Result<Vec<u32>, ch32rv_dmi::DmiError> {
        ch32rv_dmi::DtmAccess::dmi_sequence(self.t, ops)
    }
}

/// en: RTT through a hart other than 0, all by the Debug Module over raw DMI (halt, memory,
/// resume); the probe's ops are hart 0's only.
/// ja: hart 0 以外を相手にする RTT。すべて生の DMI 越しの Debug Module で。
struct HartRtt<'a, 'b>(OnHart<'a, 'b>);

impl crate::source::RttTarget for HartRtt<'_, '_> {
    fn is_halted(&mut self) -> Result<bool, ch32rv_dmi::DmiError> {
        ch32rv_dmi::DebugModule::new(&mut self.0).is_halted()
    }
    fn halt(&mut self) -> Result<(), ch32rv_dmi::DmiError> {
        ch32rv_dmi::DebugModule::new(&mut self.0).halt()
    }
    fn resume(&mut self) -> Result<(), ch32rv_dmi::DmiError> {
        ch32rv_dmi::DebugModule::new(&mut self.0).resume()
    }
    fn read(&mut self, addr: u32, len: u32) -> Result<Vec<u8>, ch32rv_dmi::DmiError> {
        ch32rv_dmi::DebugModule::new(&mut self.0).read_mem(addr, len)
    }
    fn write(&mut self, addr: u32, data: &[u8]) -> Result<(), ch32rv_dmi::DmiError> {
        ch32rv_dmi::DebugModule::new(&mut self.0).write_mem(addr, data)
    }
}

/// en: `len` bytes at `addr` read through `hart` with the Debug Module over raw DMI: the hart is
/// halted for the read and resumed if it was running, and DATA0 / DATA1 (where a running
/// program's dmseq / DMDATA console keeps its frame) are put back before it runs.
/// ja: `hart` 越しに DM で読む。走っていれば止めて読み、DATA0 / DATA1 を戻してから走らせる。
fn read_on_hart(t: &mut OepDtm<'_>, hart: u32, addr: u32, len: u32) -> Result<Vec<u8>, String> {
    on_hart(t, hart, |dm| dm.read_mem(addr, len))
}

/// en: `f` on `hart`'s Debug Module over raw DMI, as [`read_on_hart`] does: halted for it if it
/// was running, DATA0 / DATA1 put back before it runs again.
/// ja: `hart` の DM で `f` をする(走っていれば止め、DATA0 / DATA1 を戻して走らせる)。
fn on_hart<T>(
    t: &mut OepDtm<'_>,
    hart: u32,
    f: impl FnOnce(&mut ch32rv_dmi::DebugModule<'_, OnHart<'_, '_>>) -> Result<T, ch32rv_dmi::DmiError>,
) -> Result<T, String> {
    let mut h = OnHart { t, hart };
    let was_running = !ch32rv_dmi::DebugModule::new(&mut h)
        .is_halted()
        .map_err(|e| e.to_string())?;
    if was_running {
        ch32rv_dmi::DebugModule::new(&mut h)
            .halt()
            .map_err(|e| format!("halt: {e}"))?;
    }
    let kept = h.keep_data();
    let r = f(&mut ch32rv_dmi::DebugModule::new(&mut h)).map_err(|e| e.to_string());
    h.restore_data(kept);
    if was_running {
        let _ = ch32rv_dmi::DebugModule::new(&mut h).resume();
    }
    r
}

/// en: `f` on the Debug Module through core 0 or, on a CH32H417 when it fails there, again from the
/// start through core 1 over raw DMI (halted for it, DATA0 / DATA1 kept, resumed if it ran), as
/// [`Attached::read_words_any`] does for memory. For whole FLASH-controller operations that are
/// safe to run again from the start (an erase, an option-byte erase + program, which begins from a
/// clean controller): with a V5F build running, core 0's memory access fails with cmderr 3 now
/// and then (4 in 30 page erases, 2026-11-19), and an option write stopped between its erase and
/// its program leaves the option bytes erased, read protection on at the next reset.
/// ja: core 0 の DM で `f` をし、H417 で失敗したら core 1 で最初からやり直す。最初からやり直して
/// よい FLASH controller の操作(消去、option の消去+書き込み)用。V5F のビルドが走っていると core 0
/// のメモリアクセスがときどき cmderr 3 になり、option の消去と書き込みの間で止まると保護がかかる。
pub(crate) fn on_flash_dm<T>(
    x: &mut Attached<'_>,
    f: impl FnMut(
        &mut ch32rv_dmi::DebugModule<'_, crate::cmd_target::DynDtm<'_>>,
    ) -> Result<T, ch32rv_dmi::DmiError>,
) -> Result<T, String> {
    let family = x.family.clone();
    flash_dm_on(&mut x.t, family.as_deref(), f)
}

/// [`on_flash_dm`] on the bare transport, with the target's family.
pub(crate) fn flash_dm_on<T>(
    t: &mut OepDtm<'_>,
    family: Option<&str>,
    mut f: impl FnMut(
        &mut ch32rv_dmi::DebugModule<'_, crate::cmd_target::DynDtm<'_>>,
    ) -> Result<T, ch32rv_dmi::DmiError>,
) -> Result<T, String> {
    let first = {
        let mut d = crate::cmd_target::DynDtm(t);
        f(&mut ch32rv_dmi::DebugModule::new(&mut d))
    };
    match first {
        Ok(v) => Ok(v),
        Err(e0) if family == Some("CH32H417") => {
            resume_after(t);
            let mut h = OnHart::new(t, 1);
            let was_running = !ch32rv_dmi::DebugModule::new(&mut h)
                .is_halted()
                .map_err(|e| format!("{e0}; core 1: {e}"))?;
            if was_running {
                ch32rv_dmi::DebugModule::new(&mut h)
                    .halt()
                    .map_err(|e| format!("{e0}; core 1 halt: {e}"))?;
            }
            let kept = h.keep_data();
            let r = {
                let mut d = crate::cmd_target::DynDtm(&mut h);
                f(&mut ch32rv_dmi::DebugModule::new(&mut d))
            };
            h.restore_data(kept);
            if was_running {
                let _ = ch32rv_dmi::DebugModule::new(&mut h).resume();
            }
            r.map_err(|e1| format!("{e0}; through core 1: {e1}"))
        }
        Err(e) => Err(e.to_string()),
    }
}

/// en: Memory through core 0 (the probe's ops), or - on a CH32H417 whose core 0 answers no memory
/// access (a V5F build running: cmderr 3, 2026-11-13) - through core 1 over raw DMI. Core 0 is let
/// run first: a raw DMI write while the probe holds it halted makes the probe drop the s0 / s1 /
/// a0 / a1 it kept (see the RTT notes).
/// ja: core 0(probe の op)でメモリを読み書きし、core 0 が答えない H417(V5F のビルド)では core 1
/// で。probe が core 0 を止めている間に生の DMI を書くと退避した register を捨てるので、先に走らせる。
impl Attached<'_> {
    pub(crate) fn read_words_any(&mut self, addr: u32, count: usize) -> Result<Vec<u32>, String> {
        let words = |b: Vec<u8>| -> Vec<u32> {
            b.as_chunks::<4>()
                .0
                .iter()
                .map(|c| u32::from_le_bytes(*c))
                .collect()
        };
        if self.core != 0 {
            return read_on_hart(&mut self.t, self.core, addr, (count * 4) as u32).map(words);
        }
        match self.t.read_words(addr, count) {
            Ok(w) => Ok(w),
            Err(e0) if self.family.as_deref() == Some("CH32H417") => {
                resume_after(&mut self.t);
                read_on_hart(&mut self.t, 1, addr, (count * 4) as u32)
                    .map(words)
                    .map_err(|e1| format!("{e0}; through core 1: {e1}"))
            }
            Err(e) => Err(e.to_string()),
        }
    }

    /// FLASH_OBR.RDPRT, as [`crate::cmd_flash::read_protected`] over a WCH-Link.
    fn read_protected(&mut self) -> bool {
        self.read_words_any(crate::cmd_isp::FLASH_OBR, 1)
            .is_ok_and(|w| {
                w.first()
                    .is_some_and(|v| v & crate::cmd_isp::OBR_RDPRT != 0)
            })
    }

    fn write_words_any(&mut self, addr: u32, words: &[u32]) -> Result<(), String> {
        match self.t.write_words(addr, words) {
            Ok(()) => Ok(()),
            Err(e0) if self.family.as_deref() == Some("CH32H417") => {
                resume_after(&mut self.t);
                let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
                on_hart(&mut self.t, 1, |dm| dm.write_mem(addr, &bytes))
                    .map_err(|e1| format!("{e0}; through core 1: {e1}"))
            }
            Err(e) => Err(e.to_string()),
        }
    }
}

/// en: `--core` other than 0 is a CH32H417's core 1 (V5F); elsewhere there is no other hart.
/// ja: 0 以外の `--core` は CH32H417 の core 1 だけ。
pub(crate) fn other_hart_here(x: &Attached<'_>) -> Result<(), String> {
    if x.core == 0 || (x.core == 1 && x.family.as_deref() == Some("CH32H417")) {
        Ok(())
    } else {
        Err(format!(
            "--core {} requires an attached CH32H417 target (here: {})",
            x.core,
            x.family.as_deref().unwrap_or("unknown")
        ))
    }
}

/// The family a WCH chip id resolves to in the built-in DB.
fn family_of(chip_id: Option<u32>) -> Option<String> {
    chip_id.and_then(
        |id| match ch32rv_target::Db::builtin().resolve_by_chip_id(id) {
            ch32rv_target::Resolution::Sku(s) => Some(s.family.clone()),
            ch32rv_target::Resolution::Family(f, _) => Some(f),
            ch32rv_target::Resolution::Unknown => None,
        },
    )
}

/// en: The target's individual name (host guide §5.3): `<family>-<unique id hex>`, both lowercase
/// (`ch32x035-1ff9abcd880ebc48`). ja: target の個体名。
fn target_name(x: &mut Attached<'_>) -> Option<String> {
    let family = x.family.clone()?.to_ascii_lowercase();
    Some(format!("{family}-{}", read_uid(x)?))
}

pub(crate) fn target_info(cli: &Cli, a: &OepAddr) -> ExitCode {
    const CMD: &str = "target.info";
    with_attached(cli, CMD, a, false, |x| {
        let part = part_of(cli, x.chip_id);
        let sku = part.sku.as_ref();
        let flash = part.geometry.map(|g| g.0);
        let sram = part.geometry.map(|g| g.1);
        let (uid, uid_why) = match read_uid_why(x) {
            Ok(u) => (Some(u), None),
            Err(why) => (None, Some(why)),
        };
        let warnings: Vec<ch32rv_contract::Warning> = uid_why
            .iter()
            .map(|why| ch32rv_contract::Warning {
                code: "uid-unavailable".to_owned(),
                msg: why.clone(),
            })
            .collect();
        if cli.json {
            let mut env = ResultEnvelope::success(CMD);
            env.warnings = warnings;
            // The same `target` block the WCH-Link path fills, so a caller reads one place.
            env.target = Some(ch32rv_contract::envelope::TargetReport {
                sku: sku.map(|s| s.sku.clone()),
                family: x.family.clone(),
                chip_id: x.chip_id.map(|c| format!("0x{c:08x}")),
                uid: uid.clone(),
                verified: sku.map(|s| s.verified),
                provisional: sku.map(|s| s.provisional),
                protected: None,
                flash_bytes: flash,
            });
            env.result = Some(serde_json::json!({
                "probe": { "kind": "oep" },
                "target": {
                    "chip_id": x.chip_id.map(|c| format!("0x{c:08x}")),
                    "family": x.family,
                    "sku": sku.map(|s| s.sku.clone()),
                    "sku_candidates": part.candidates,
                    "uid": uid,
                    "flash_bytes": flash,
                    "sram_bytes": sram,
                },
            }));
            crate::print_envelope(&env)
        } else {
            println!("probe:    OEP");
            match x.chip_id {
                Some(c) => println!("chip_id:  0x{c:08x}"),
                None => println!("chip_id:  (the probe read none)"),
            }
            println!("family:   {}", x.family.as_deref().unwrap_or("unknown"));
            println!("uid:      {}", uid.as_deref().unwrap_or("-"));
            for w in &warnings {
                eprintln!("warning[{}]: {}", w.code, w.msg);
            }
            if let Some(s) = sku {
                println!("sku:      {}", s.sku);
            } else if !part.candidates.is_empty() {
                println!(
                    "sku:      - (one of {}; --chip names it)",
                    part.candidates.join(", ")
                );
            } else if let (Some(id), Some(f)) = (x.chip_id, x.family.as_deref()) {
                println!("sku:      - (chip_id not in DB)");
                eprintln!(
                    "warning[sku-unknown]: {}",
                    crate::cmd_target::unlisted_id(&ch32rv_target::Db::builtin(), f, id)
                );
            }
            if let Some((f, r)) = part.geometry {
                println!("flash:    {} KiB", f / 1024);
                println!("sram:     {} KiB", r / 1024);
            }
            ExitCode::SUCCESS
        }
    })
}

/// en: `probe info` on an OEP probe, lock-free: what fn 0's describe says (firmware, model, unit
/// id, chip, max_op_ms), the interfaces it lists, and the ports its labels name.
/// ja: OEP の probe の `probe info`(lock 無し): fn 0 の describe、interface の一覧、ラベルの口。
pub(crate) fn probe_info(cli: &Cli, a: &OepAddr) -> ExitCode {
    const CMD: &str = "probe.info";
    let mut p = match connect(cli, CMD, a) {
        Ok(p) => p,
        Err(c) => return c,
    };
    let describe = match p.describe(oep_core::FN) {
        Ok(d) => d,
        Err(e) => return oep_fail(cli, CMD, e),
    };
    let text = |tag: u8| {
        describe
            .iter()
            .find(|t| t.tag == tag)
            .map(|t| String::from_utf8_lossy(&t.value).into_owned())
    };
    use oep_core::tlvs::describe as d;
    let firmware = text(d::FIRMWARE);
    let model = text(d::MODEL);
    let unit_id = text(d::UNIT_ID);
    let chip = text(d::CHIP);
    let max_op_ms = describe
        .iter()
        .find(|t| t.tag == d::MAX_OP_MS && t.value.len() == 4)
        .map(|t| u32::from_le_bytes([t.value[0], t.value[1], t.value[2], t.value[3]]));
    let interfaces = p.list("").unwrap_or_default();
    let labels = ch32rv_oep::config::labels(&mut p).unwrap_or_default();
    let ports = ch32rv_oep::config::ports_named(&labels);
    if cli.json {
        let mut env = ResultEnvelope::success(CMD);
        env.result = Some(serde_json::json!({
            "probe": {
                "kind": "oep",
                "firmware": firmware,
                "model": model,
                "unit_id": unit_id,
                "chip": chip,
                "max_op_ms": max_op_ms,
                "interfaces": interfaces.iter().map(|i| serde_json::json!({
                    "fn": i.func, "name": i.name, "instance": i.instance, "revision": i.revision,
                })).collect::<Vec<_>>(),
                "ports": ports,
                "labels": labels.iter().map(|(c, l)| serde_json::json!({ "channel": c, "label": l }))
                    .collect::<Vec<_>>(),
            }
        }));
        crate::print_envelope(&env)
    } else {
        let or = |v: &Option<String>| v.clone().unwrap_or_else(|| "-".to_owned());
        println!("probe:      OEP");
        println!("model:      {}", or(&model));
        println!("unit id:    {}", or(&unit_id));
        println!("chip:       {}", or(&chip));
        println!("firmware:   {}", or(&firmware));
        if let Some(ms) = max_op_ms {
            println!("max_op_ms:  {ms}");
        }
        println!(
            "ports:      {}",
            if ports.is_empty() {
                "(none named)".to_owned()
            } else {
                ports.join(", ")
            }
        );
        println!("interfaces:");
        for i in &interfaces {
            println!(
                "  fn {:<3} {}/{} (revision {})",
                i.func, i.name, i.instance, i.revision
            );
        }
        ExitCode::SUCCESS
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_target_that_does_not_answer_is_said_so() {
        // An unpowered CH32V003 behind an OEP probe (2026-12-09): outcome 0x01 on the attach.
        let e = ch32rv_oep::session::OepError::Failed {
            outcome: 0x01,
            payload: Vec::new(),
        };
        assert_eq!(
            super::attach_text(&e),
            "the target did not answer the probe (outcome 0x01)"
        );
        let hint = super::no_answer_hint(super::WireKind::Swio, None);
        assert!(
            hint.contains("powered") && hint.contains("SWIO and GND"),
            "{hint}"
        );
        let other = ch32rv_oep::session::OepError::Malformed("x".to_owned());
        assert_eq!(super::attach_text(&other), other.to_string());
    }

    #[test]
    fn a_unit_id_matches_a_serial_case_aside() {
        let serials = vec!["30EDA0E31108".to_owned(), "9489dd2ae0953650".to_owned()];
        assert!(super::unit_among("30eda0e31108", &serials));
        assert!(super::unit_among("9489DD2AE0953650", &serials));
        assert!(!super::unit_among("0070070d9394", &serials));
        assert!(!super::unit_among("", &serials));
    }

    #[test]
    fn a_chunk_tells_what_did_not_arrive() {
        let chunk = |gap, data: &[u8], breaks: Vec<usize>| ch32rv_oep::stream::Chunk {
            data: data.to_vec(),
            gap,
            breaks,
            ..Default::default()
        };
        let told = |l: &mut crate::source::Losses| {
            let n = l.take(true);
            n.iter().map(|x| x.0).collect::<Vec<_>>()
        };
        let mut l = crate::source::Losses::default();
        // Before the first byte read: nobody was there to take it.
        super::count_losses(&chunk(0, b"abc", vec![0]), &mut l);
        assert!(told(&mut l).is_empty());
        super::count_losses(&chunk(0, b"def", vec![0]), &mut l);
        assert_eq!(told(&mut l), ["output-discarded"]);
        super::count_losses(&chunk(5, b"", vec![]), &mut l);
        assert_eq!(told(&mut l), ["output-lost"]);
        let mut l = crate::source::Losses::default();
        super::count_losses(&chunk(0, b"abc", vec![2]), &mut l);
        assert_eq!(told(&mut l), ["output-discarded"]);
    }

    #[test]
    fn a_discard_mid_line_breaks_the_line() {
        let chunk = |data: &[u8], breaks: Vec<usize>| ch32rv_oep::stream::Chunk {
            data: data.to_vec(),
            breaks,
            ..Default::default()
        };
        let mut mid = false;
        assert_eq!(super::with_breaks(chunk(b"abc", vec![]), &mut mid), b"abc");
        // A break at the first byte, after an unfinished line from the last chunk.
        assert_eq!(
            super::with_breaks(chunk(b"de\nf", vec![0]), &mut mid),
            b"\nde\nf"
        );
        // At a line start nothing is added; mid-line it is.
        assert_eq!(
            super::with_breaks(chunk(b"\ngh", vec![1, 2]), &mut mid),
            b"\ng\nh"
        );
        assert!(mid);
        // Bytes gone before this chunk: the open line ends there too, once.
        let mut gone = chunk(b"i\n", vec![0]);
        gone.gap = 9;
        assert_eq!(super::with_breaks(gone.clone(), &mut mid), b"\ni\n");
        assert_eq!(super::with_breaks(gone, &mut mid), b"i\n");
    }
}
