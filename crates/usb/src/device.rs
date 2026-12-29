//! en: Device enumeration and blocking bulk transfers. Enumeration is always nusb; a
//! transfer backend is chosen per device at open time: nusb (WinUSB on Windows) first,
//! and on Windows a fallback to WCH's stock vendor driver via `ch32rv-usb-wch-win` when
//! nusb cannot open the interface (docs/windows-wch-driver.ja.md §4). This module is the
//! only place that touches backend types; everything else sees [`UsbDeviceInfo`] /
//! [`UsbInterface`].
//!
//! ja: 列挙とブロッキング bulk 転送。列挙は常に nusb。転送 backend は open 時に device
//! 単位で選ぶ: まず nusb(Windows では WinUSB)、Windows で開けない場合のみ WCH 純正
//! ドライバ経路(`ch32rv-usb-wch-win`)へフォールバック(docs/windows-wch-driver.ja.md §4)。
//! backend の型に触るのはこの module だけで、外には [`UsbDeviceInfo`] / [`UsbInterface`]
//! しか見せない。

use std::io;
use std::time::Duration;

use nusb::MaybeFuture;
use nusb::transfer::{Buffer, Bulk, In, Out};
use thiserror::Error;

/// The WCH-Link data endpoint pair, assumed until `open_data_endpoints` names one.
const DATA_EP_OUT: u8 = 0x02;
const DATA_EP_IN: u8 = 0x82;

#[derive(Debug, Error)]
#[non_exhaustive]
pub enum UsbError {
    #[error("failed to enumerate USB devices: {0}")]
    Enumerate(String),
    #[error("access denied opening device (permissions / driver binding): {0}")]
    AccessDenied(String),
    #[error("device busy (already claimed by another process): {0}")]
    Busy(String),
    #[error("failed to open device: {0}")]
    Open(String),
    #[error("the USB device has no usable bulk endpoint {0:#04x}")]
    Endpoint(u8),
    #[error("USB transfer timed out")]
    Timeout,
    #[error("USB transfer failed: {0}")]
    Transfer(String),
}

pub(crate) fn classify_open_error(e: impl Into<io::Error>) -> UsbError {
    let e: io::Error = e.into();
    match e.kind() {
        io::ErrorKind::PermissionDenied => UsbError::AccessDenied(e.to_string()),
        io::ErrorKind::ResourceBusy => UsbError::Busy(e.to_string()),
        // nusb reports a claimed interface as "interface is busy (errno 16)" without the kind.
        _ if e.raw_os_error() == Some(16) || e.to_string().contains("errno 16") => {
            UsbError::Busy(e.to_string())
        }
        // On macOS and Windows its own error says so.
        _ if e
            .get_ref()
            .and_then(|e| e.downcast_ref::<nusb::Error>())
            .is_some_and(|e| e.kind() == nusb::ErrorKind::Busy) =>
        {
            UsbError::Busy(e.to_string())
        }
        _ => UsbError::Open(e.to_string()),
    }
}

/// How long [`UsbDeviceInfo::dfu_detach`] waits for an interface something else holds.
const DETACH_BUSY_WAIT: Duration = Duration::from_secs(8);

/// en: A failed control transfer. Linux refuses one to an interface that another driver or process
/// holds with EBUSY (16), before anything goes out; nusb has no name for it.
/// ja: control 転送の失敗。Linux は、ほかが持つ interface への転送を送る前に EBUSY で断る。
fn classify_control_error(e: nusb::transfer::TransferError) -> UsbError {
    match e {
        #[cfg(target_os = "linux")]
        nusb::transfer::TransferError::Unknown(16) => {
            UsbError::Busy("the interface is in use (errno 16)".into())
        }
        e => UsbError::Transfer(e.to_string()),
    }
}

/// en: Claim `interface`, giving a device that has just appeared time to settle. macOS (nusb's
/// IOKit backend) finds an interface only once the OS has published its IOUSBHostInterface,
/// which a device that has just enumerated - a bootloader ch32rv was waiting for - may not have
/// yet, or not at all while the device is unconfigured: the claim says "interface not found". On
/// that, the device's configuration is set (errors ignored: nusb assumes a single-configuration
/// device configured, and Linux / Windows configure it themselves) and the claim is tried again
/// for up to about a second. Any other error comes back at once.
/// ja: interface を claim する。現れたばかりの device には落ち着く時間をやる。macOS では OS が
/// interface を公開するまで(未設定の configuration のままなら公開されない)「interface not found」に
/// なるので、configuration を設定して 1 秒ほど claim を試し直す。ほかのエラーはすぐ返す。
pub(crate) fn claim_settled(
    device: &nusb::Device,
    interface: u8,
) -> Result<nusb::Interface, nusb::Error> {
    claim_settled_with(device, interface, false)
}

/// en: [`claim_settled`], detaching a kernel driver first when `detach` (DFU, HID).
/// ja: [`claim_settled`] の、`detach` ならカーネルのドライバを外して取る版(DFU、HID)。
pub(crate) fn claim_settled_with(
    device: &nusb::Device,
    interface: u8,
    detach: bool,
) -> Result<nusb::Interface, nusb::Error> {
    let mut tries = 0;
    loop {
        let claimed = if detach {
            device.detach_and_claim_interface(interface).wait()
        } else {
            device.claim_interface(interface).wait()
        };
        match claimed {
            Err(e) if e.kind() == nusb::ErrorKind::NotFound && tries < 20 => {
                if tries == 0
                    && let Some(value) = device
                        .configurations()
                        .next()
                        .map(|c| c.configuration_value())
                {
                    let _ = device.set_configuration(value).wait();
                }
                tries += 1;
                std::thread::sleep(Duration::from_millis(50));
            }
            r => return r,
        }
    }
}

/// en: Information about one enumerated USB device. Wraps `nusb::DeviceInfo` without exposing it,
/// or - under `--replay` - the identity recorded in a capture fixture.
/// ja: 列挙された USB device 1 つ分の情報。`nusb::DeviceInfo` を隠蔽して包む(`--replay` 時は
/// capture fixture に記録された識別子)。
#[derive(Clone)]
pub struct UsbDeviceInfo {
    inner: Inner,
}

#[derive(Clone)]
enum Inner {
    Nusb(nusb::DeviceInfo),
    /// A device reconstructed from a `--replay` capture fixture (no real hardware).
    Replay(crate::replay::ReplayDevice),
}

/// en: Whether a serial port's USB serial is the device's. Case aside: on Windows the port's comes
/// from the device instance ID, which Windows keeps in upper case, and the device's from its
/// descriptor. An OEP probe's lower-case serial never matched there, so the probe had no serial
/// port and `arduino discovery` left it out (2026-12-29).
/// ja: serial port の USB の serial が device のものか。大小は区別しない。Windows の port の側は
/// instance ID(大文字にそろえて保たれる)から、device の側は descriptor から来る。小文字の serial の
/// OEP の probe は一致せず、serial port が無いことになり、`arduino discovery` にも出なかった。
#[cfg_attr(target_os = "linux", allow(dead_code))]
fn same_serial(port: Option<&str>, device: Option<&str>) -> bool {
    match (port, device) {
        (Some(p), Some(d)) => p.eq_ignore_ascii_case(d),
        (p, d) => p == d,
    }
}

#[cfg(test)]
#[test]
fn a_ports_serial_is_compared_case_aside() {
    assert!(same_serial(Some("E4B063B49F2C"), Some("e4b063b49f2c")));
    assert!(same_serial(Some("434A124C5596"), Some("434A124C5596")));
    assert!(same_serial(None, None));
    assert!(!same_serial(Some("E4B063B49F2C"), Some("e4b063b49f2d")));
    assert!(!same_serial(Some("6"), None));
}

impl UsbDeviceInfo {
    /// en: The driver the OS bound to the whole device, when it is one ch32rv cannot open the
    /// device through, read without opening it. Windows only: a composite probe that ch32rv can
    /// use sits under `usbccgp` (its interfaces on WinUSB or WCH's CH375 driver); anything else at
    /// the device level - typically usbipd's stub holding a device shared to WSL - fails the open
    /// with "incompatible driver". `None` elsewhere and when the driver is unknown.
    /// ja: OS が device 全体に付けた driver が、ch32rv が開けないものならその名前(開かずに読む)。
    /// Windows のみ: 使える複合 probe は `usbccgp` の下(interface は WinUSB か WCH の CH375)。device
    /// 全体に別の driver(WSL へ共有中の usbipd の stub など)が付いていると open が失敗する。
    pub fn foreign_driver(&self) -> Option<String> {
        #[cfg(windows)]
        if let Inner::Nusb(d) = &self.inner {
            return d
                .driver()
                .filter(|n| {
                    let n = n.to_ascii_lowercase();
                    n != "usbccgp" && n != "winusb" && !n.starts_with("ch375")
                })
                .map(str::to_owned);
        }
        None
    }

    /// A hub (device class 9), which no HID interface or serial port of ours belongs to.
    #[cfg(any(target_os = "linux", windows))]
    fn is_hub(&self) -> bool {
        matches!(&self.inner, Inner::Nusb(d) if d.class() == 9)
    }

    /// The nusb device behind this one (`None` under `--replay`).
    pub(crate) fn nusb_info(&self) -> Option<&nusb::DeviceInfo> {
        match &self.inner {
            Inner::Nusb(d) => Some(d),
            Inner::Replay(_) => None,
        }
    }
}

impl std::fmt::Debug for UsbDeviceInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UsbDeviceInfo")
            .field("vid", &format_args!("{:04x}", self.vid()))
            .field("pid", &format_args!("{:04x}", self.pid()))
            .field("serial", &self.serial())
            .field("topology", &self.topology())
            .finish()
    }
}

impl UsbDeviceInfo {
    pub fn vid(&self) -> u16 {
        match &self.inner {
            Inner::Nusb(d) => d.vendor_id(),
            Inner::Replay(d) => d.vid,
        }
    }

    pub fn pid(&self) -> u16 {
        match &self.inner {
            Inner::Nusb(d) => d.product_id(),
            Inner::Replay(d) => d.pid,
        }
    }

    pub fn serial(&self) -> Option<&str> {
        match &self.inner {
            Inner::Nusb(d) => d.serial_number(),
            Inner::Replay(d) => d.serial.as_deref(),
        }
    }

    pub fn product(&self) -> Option<&str> {
        match &self.inner {
            Inner::Nusb(d) => d.product_string(),
            Inner::Replay(d) => d.product.as_deref(),
        }
    }

    pub fn manufacturer(&self) -> Option<&str> {
        match &self.inner {
            Inner::Nusb(d) => d.manufacturer_string(),
            Inner::Replay(_) => None,
        }
    }

    /// "VID:PID" in lowercase hex.
    pub fn usb_id(&self) -> String {
        format!("{:04x}:{:04x}", self.vid(), self.pid())
    }

    /// en: Stable physical location: `<bus>-<port.port...>` (the `usb:` selector value).
    /// Falls back to the device address when the port chain is unknown.
    /// ja: 物理位置: `<bus>-<port.port...>`(`usb:` selector の値)。port chain が
    /// 取れない環境では device address で代替する。
    pub fn topology(&self) -> String {
        let d = match &self.inner {
            Inner::Nusb(d) => d,
            Inner::Replay(r) => return r.topology.clone(),
        };
        let bus = d.bus_id().trim_start_matches('0');
        let bus = if bus.is_empty() { "0" } else { bus };
        let chain = d.port_chain();
        if chain.is_empty() {
            format!("{bus}-addr{}", d.device_address())
        } else {
            let ports: Vec<String> = chain.iter().map(u8::to_string).collect();
            format!("{bus}-{}", ports.join("."))
        }
    }

    /// en: The position only when the OS gives the port chain (it survives a replug into the same
    /// port); `None` where [`Self::topology`] falls back to the device address, which changes on
    /// every replug and so names nothing stable.
    /// ja: port chain が取れるときだけの位置(同じ口への挿し直しでも変わらない)。device address に
    /// 落ちるとき(挿し直しで変わる)は `None`。
    pub fn stable_topology(&self) -> Option<String> {
        let t = self.topology();
        (!t.contains("-addr")).then_some(t)
    }

    /// en: The ID a port address names this probe by (`wchlink://<id>`, docs/freeze-decisions.ja.md
    /// §2): its USB serial, else `usb-<bus>-<ports>` from a stable position; `None` when it has
    /// neither (such a device is selected with `--probe`).
    /// ja: port の address がこの probe を指す ID。USB の serial、無ければ安定した位置の
    /// `usb-<bus>-<ports>`。どちらも無ければ `None`(`--probe` で指定する)。
    pub fn port_id(&self) -> Option<String> {
        match self.serial().filter(|s| !s.is_empty()) {
            Some(s) => Some(s.to_owned()),
            None => self.stable_topology().map(|t| format!("usb-{t}")),
        }
    }

    /// en: Serial-port device nodes (CDC etc.) belonging to this USB device, e.g.
    /// "/dev/ttyACM5". Linux walks sysfs; elsewhere the serialport list is matched by VID/PID/serial.
    /// ja: この USB device に属する serial port ノード(CDC 等)。Linux は sysfs 走査、
    /// 他 OS は VID/PID/serial で serialport の一覧と突き合わせる。
    pub fn serial_ports(&self) -> Vec<String> {
        let nusb = match &self.inner {
            Inner::Nusb(d) => d,
            Inner::Replay(r) => return r.ports.clone(),
        };
        #[cfg(target_os = "linux")]
        {
            let _ = nusb;
            self.class_nodes("tty")
        }
        // en: Elsewhere the OS names the port (COM3, /dev/cu.usbmodem…) and reports the USB
        // device behind it by VID/PID/serial only, not by position. Two serial-less devices with
        // the same VID:PID then both claim both ports, which a serial port path resolves as ambiguous.
        // ja: 他 OS は port 名と、その裏の USB の VID/PID/serial しか教えない(位置は無い)。serial の
        // 無い同 VID:PID が 2 台あると両方が両方の port を持ち、serial port の path は曖昧として断る。
        #[cfg(not(target_os = "linux"))]
        {
            let (vid, pid, serial) = (nusb.vendor_id(), nusb.product_id(), nusb.serial_number());
            let Ok(all) = serialport::available_ports() else {
                return Vec::new();
            };
            let mut ports: Vec<String> = all
                .into_iter()
                .filter_map(|p| match p.port_type {
                    serialport::SerialPortType::UsbPort(u)
                        if u.vid == vid
                            && u.pid == pid
                            && same_serial(u.serial_number.as_deref(), serial) =>
                    {
                        Some(p.port_name)
                    }
                    _ => None,
                })
                .collect();
            ports.sort();
            ports
        }
    }

    /// en: The interfaces' names (iInterface) as the OS read them at enumeration, without opening
    /// the device: `(interface number, name)`. What identifies an OEP probe until OEP has a PID.
    /// ja: OS が列挙のときに読んだ interface の名前(iInterface)。device を開かずに読める。
    pub fn interface_names(&self) -> Vec<(u8, String)> {
        match &self.inner {
            Inner::Nusb(d) => d
                .interfaces()
                .filter_map(|i| {
                    i.interface_string()
                        .map(|n| (i.interface_number(), n.to_owned()))
                })
                .collect(),
            Inner::Replay(_) => Vec::new(),
        }
    }

    /// en: The interface number of a USB DFU 1.1 run-time interface (class `0xfe`, subclass
    /// `0x01`, protocol `0x01`): a running application that offers to detach into a bootloader.
    /// Read without opening the device. Only the run-time half of DFU: such a device need not
    /// support DFU download at all (ch32rv uses it to reach WCH's factory ISP).
    /// ja: DFU 1.1 の run-time interface の番号(開かずに読む)。DFU のうち run-time 側だけで、DFU の
    /// download に対応している必要は無い(ch32rv は WCH の factory ISP へ入る合図に使う)。
    pub fn dfu_runtime_interface(&self) -> Option<u8> {
        match &self.inner {
            Inner::Nusb(d) => d
                .interfaces()
                .find(|i| i.class() == 0xfe && i.subclass() == 0x01 && i.protocol() == 0x01)
                .map(|i| i.interface_number()),
            Inner::Replay(_) => None,
        }
    }

    /// en: Whether the device has a USB mass storage interface (class `0x08`): a USB drive.
    /// ja: mass storage の interface(class `0x08`)を持つか(USB のドライブ)。
    pub fn has_mass_storage(&self) -> bool {
        match &self.inner {
            Inner::Nusb(d) => d.interfaces().any(|i| i.class() == 0x08),
            Inner::Replay(_) => false,
        }
    }

    /// en: Whether the device runs at low speed (1.5 Mbit/s), as the OS reports it without opening
    /// the device: a CH32 application on a software USB (rv003usb, ArduinoCore-CH32RV's
    /// CH32RVSoftUsbDevice) does, the chips' USB peripherals never do. `false` when unknown.
    /// ja: low speed(1.5 Mbit/s)か(開かずに OS の報告で)。ソフトウェア USB のアプリはそう、
    /// チップの USB 周辺は決してそうでない。分からなければ `false`。
    pub fn is_low_speed(&self) -> bool {
        match &self.inner {
            Inner::Nusb(d) => d.speed() == Some(nusb::Speed::Low),
            Inner::Replay(_) => false,
        }
    }

    /// en: The interface number of a USB DFU 1.1 DFU-mode interface (class `0xfe`, subclass
    /// `0x01`, protocol `0x02`): a device that takes DFU_DNLOAD now. Read without opening it.
    /// ja: DFU 1.1 の DFU mode の interface の番号(DFU_DNLOAD を受ける)。開かずに読む。
    pub fn dfu_mode_interface(&self) -> Option<u8> {
        match &self.inner {
            Inner::Nusb(d) => d
                .interfaces()
                .find(|i| i.class() == 0xfe && i.subclass() == 0x01 && i.protocol() == 0x02)
                .map(|i| i.interface_number()),
            Inner::Replay(_) => None,
        }
    }

    /// en: Send DFU_DETACH (`bmRequestType 0x21`, `bRequest 0`, `wValue` = `timeout_ms`, `wIndex`
    /// = `interface`, no data) to a DFU run-time interface. The interface is claimed for it where
    /// it can be (Windows needs that, through WinUSB); on Linux / macOS a device-level control
    /// transfer is the fallback. A device may detach before it completes the status stage, so the
    /// caller decides whether an error here matters. While something else holds the interface (a
    /// device that has just enumerated: EBUSY on 7 of 24 CH32H417 at SuperSpeed, once for over
    /// 2 s) nothing goes out: that is waited out for up to [`DETACH_BUSY_WAIT`], then `Busy`.
    /// ja: DFU run-time interface へ DFU_DETACH を送る。claim できればその interface で(Windows は
    /// WinUSB で必須)、Linux / macOS は device の control 転送に退く。status stage の前に切れる device
    /// があるので、ここのエラーを気にするかは呼び出し側が決める。ほかが interface を持っている間(列挙
    /// 直後)は何も出ていかないので、空くまで待ち、空かなければ `Busy`。
    pub fn dfu_detach(&self, interface: u8, timeout_ms: u16) -> Result<(), UsbError> {
        use nusb::transfer::{ControlOut, ControlType, Recipient};
        let Inner::Nusb(info) = &self.inner else {
            return Err(UsbError::Open("replay device cannot be detached".into()));
        };
        let device = info.open().wait().map_err(classify_open_error)?;
        let req = ControlOut {
            control_type: ControlType::Class,
            recipient: Recipient::Interface,
            request: 0x00,
            value: timeout_ms,
            index: u16::from(interface),
            data: &[],
        };
        let timeout = Duration::from_millis(1000);
        let deadline = std::time::Instant::now() + DETACH_BUSY_WAIT;
        loop {
            let r = match device.claim_interface(interface).wait() {
                Ok(iface) => iface.control_out(req, timeout).wait(),
                #[cfg(not(windows))]
                Err(_) => device.control_out(req, timeout).wait(),
                #[cfg(windows)]
                Err(e) => return Err(classify_open_error(e)),
            };
            match r.map_err(classify_control_error) {
                Err(UsbError::Busy(_)) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                r => return r,
            }
        }
    }

    /// en: The serial ports with the name of the USB interface each belongs to (Linux reads it from
    /// sysfs; elsewhere the name is unknown), so the one that carries OEP can be picked.
    /// ja: serial port と、それが属す USB interface の名前(Linux は sysfs、他 OS は不明)。
    pub fn serial_ports_named(&self) -> Vec<(String, Option<String>)> {
        self.serial_ports()
            .into_iter()
            .map(|p| {
                #[cfg(target_os = "linux")]
                let name = {
                    let tty = p.trim_start_matches("/dev/");
                    std::fs::read_to_string(format!("/sys/class/tty/{tty}/device/interface"))
                        .ok()
                        .map(|s| s.trim().to_owned())
                };
                #[cfg(not(target_os = "linux"))]
                let name = None;
                (p, name)
            })
            .collect()
    }

    /// en: Windows: this device's devnode instance ID (`USB\\VID_1209&PID_0001\\5&...`), to tell
    /// which USB device a HID interface belongs to. None elsewhere.
    /// ja: Windows の devnode の instance ID(HID の口がどの USB device のものか引くため)。
    pub fn windows_instance_id(&self) -> Option<String> {
        match &self.inner {
            #[cfg(windows)]
            Inner::Nusb(d) => Some(d.instance_id().to_string_lossy().into_owned()),
            _ => None,
        }
    }

    /// en: hidraw nodes belonging to this USB device (`/dev/hidraw3`), to pick the HID device
    /// at a given position. Linux only; elsewhere empty (HID paths there carry no position).
    /// ja: この USB device に属する hidraw ノード。位置で HID device を選ぶため。Linux のみ。
    pub fn hidraw_nodes(&self) -> Vec<String> {
        match &self.inner {
            Inner::Nusb(_) => {}
            Inner::Replay(_) => return Vec::new(),
        }
        #[cfg(target_os = "linux")]
        {
            self.class_nodes("hidraw")
        }
        #[cfg(not(target_os = "linux"))]
        {
            Vec::new()
        }
    }

    /// Linux: the `/dev` nodes of `class` (`tty`, `hidraw`) under this USB device.
    #[cfg(target_os = "linux")]
    fn class_nodes(&self, class: &str) -> Vec<String> {
        let Inner::Nusb(nusb) = &self.inner else {
            return Vec::new();
        };
        crate::hidraw::class_nodes(nusb.sysfs_path(), class)
    }

    /// en: Open the device and claim one interface with one bulk OUT/IN endpoint pair.
    /// nusb first; on Windows, when nusb cannot open (typically because WCH's stock
    /// driver owns the interface instead of WinUSB), fall back to the CH375 backend for
    /// the device with the same serial. The nusb error is kept when the fallback finds
    /// nothing, so non-driver failures stay diagnosable.
    /// ja: device を開き、interface 1 つと bulk OUT/IN endpoint の組を claim する。
    /// まず nusb。Windows で開けない場合(典型: WinUSB でなく WCH 純正ドライバが
    /// interface を所有)は、同一 serial の device に限り CH375 backend へフォールバック。
    /// フォールバック不成立時は nusb のエラーをそのまま返す。
    pub fn open_interface(
        &self,
        interface: u8,
        ep_out: u8,
        ep_in: u8,
    ) -> Result<UsbInterface, UsbError> {
        // Replay: no hardware is opened; transfers are served from the loaded capture fixture.
        if matches!(self.inner, Inner::Replay(_)) {
            return Ok(UsbInterface {
                backend: Backend::Replay,
                cmd_eps: (ep_out, ep_in),
                data_eps: (DATA_EP_OUT, DATA_EP_IN),
            });
        }
        // Record the device identity so a `--capture` run yields a replayable fixture.
        crate::capture::record_device(
            self.vid(),
            self.pid(),
            self.serial(),
            &self.topology(),
            self.product(),
            &self.serial_ports(),
        );
        match self.open_nusb(interface, ep_out, ep_in) {
            Ok(backend) => Ok(UsbInterface {
                backend: Backend::Nusb(Box::new(backend)),
                cmd_eps: (ep_out, ep_in),
                data_eps: (DATA_EP_OUT, DATA_EP_IN),
            }),
            #[cfg(windows)]
            Err(primary) => match self.open_ch375(interface, ep_out, ep_in) {
                Some(backend) => Ok(UsbInterface {
                    backend: Backend::Ch375(backend),
                    cmd_eps: (ep_out, ep_in),
                    data_eps: (DATA_EP_OUT, DATA_EP_IN),
                }),
                None => Err(primary),
            },
            #[cfg(not(windows))]
            Err(e) => Err(e),
        }
    }

    fn open_nusb(&self, interface: u8, ep_out: u8, ep_in: u8) -> Result<NusbBackend, UsbError> {
        let Inner::Nusb(info) = &self.inner else {
            return Err(UsbError::Open("replay device has no nusb backend".into()));
        };
        let device = info.open().wait().map_err(classify_open_error)?;
        let iface = claim_settled(&device, interface).map_err(classify_open_error)?;
        let out = iface
            .endpoint::<Bulk, Out>(ep_out)
            .map_err(|_| UsbError::Endpoint(ep_out))?;
        let inp = iface
            .endpoint::<Bulk, In>(ep_in)
            .map_err(|_| UsbError::Endpoint(ep_in))?;
        Ok(NusbBackend {
            iface,
            out,
            inp,
            data_out: None,
            data_in: None,
        })
    }

    /// en: Find this device on the CH375 (WCH stock driver) side by serial and open it.
    /// `None` on any miss or failure — the caller reports the primary nusb error instead.
    /// We deliberately fall back on every nusb open failure rather than matching the
    /// "incompatible driver" message text, which is not a stable API.
    /// The CH375 interface belongs to the vendor function (MI_00), so only interface 0
    /// is eligible; the endpoint pair is passed per transfer, not claimed.
    /// ja: CH375(WCH 純正ドライバ)側で同一 serial の device を探して開く。見つからない/
    /// 失敗時は `None`(呼び出し側が nusb の一次エラーを報告する)。nusb の
    /// 「incompatible driver」メッセージ文字列は安定 API ではないため、open 失敗全般で
    /// フォールバックを試す設計。CH375 interface は vendor function(MI_00)のものなので
    /// interface 0 のみ対象。endpoint は claim 不要で転送ごとに指定する。
    #[cfg(windows)]
    fn open_ch375(&self, interface: u8, ep_out: u8, ep_in: u8) -> Option<Ch375Backend> {
        use ch32rv_usb_wch_win::{GUID_CH375, GUID_CH375_ISP, list_interfaces};

        if interface != 0 {
            return None;
        }
        // The WCH-Link driver's GUID, and the one WCH's CH372 / CH375 driver registers for an ISP
        // bootloader (it registers no other).
        let mut candidates = list_interfaces(&GUID_CH375).unwrap_or_default();
        candidates.extend(list_interfaces(&GUID_CH375_ISP).unwrap_or_default());
        let open = |c: &ch32rv_usb_wch_win::DeviceInterface| {
            c.open().ok().map(|dev| Ch375Backend {
                dev,
                ep_out,
                ep_in,
                data_eps: None,
            })
        };
        // en: A device without a serial number (the factory ISP bootloader, 1a86:55e0) is found by
        // its Windows instance ID instead: the CH375 interface's own (a single-interface device) or
        // its parent's (a composite one). Measured on Windows: the X035's bootloader with WCH's
        // driver bound failed `isp flash` with "incompatible driver" before this.
        // ja: serial の無い device(工場の ISP の bootloader)は、Windows の instance ID で探す
        // (単独の interface の device は自分の、composite は親の)。Windows で WCH のドライバの付いた
        // X035 の bootloader が「incompatible driver」で書けなかった。
        let Some(serial) = self.serial().filter(|s| !s.is_empty()) else {
            let Inner::Nusb(d) = &self.inner else {
                return None;
            };
            let want = d.instance_id().to_string_lossy().to_uppercase();
            return candidates.iter().find_map(|c| {
                let own = c.instance_id().ok().map(|i| i.to_uppercase());
                let parent = c.parent_instance_id().ok().map(|i| i.to_uppercase());
                (own.as_deref() == Some(want.as_str()) || parent.as_deref() == Some(want.as_str()))
                    .then(|| open(c))
                    .flatten()
            });
        };
        for candidate in candidates {
            let parent = match candidate.parent_instance_id() {
                Ok(p) => p,
                Err(_) => continue,
            };
            // Parent instance ID: `USB\VID_xxxx&PID_xxxx\<serial>`.
            let candidate_serial = parent.rsplit('\\').next().unwrap_or("");
            if candidate_serial.eq_ignore_ascii_case(serial) {
                return open(&candidate);
            }
        }
        None
    }
}

/// en: The USB device a HID interface (its hidapi path) belongs to, and how it was told: on Linux
/// the device whose sysfs holds that hidraw node (the deepest, as the hubs above list it too); on
/// Windows the device whose instance ID is one of the HID collection's ancestors (the USB device,
/// or above a composite device's `MI_xx` function). Never a hub: a device that left between the two
/// listings is not in `devs`, and the next one up is the hub it was on, whose position a port was
/// once given (Windows, 2026-12-29). `Err` says why none was found (for a
/// diagnosis); other OSes have no way here and say so.
/// ja: HID の口(hidapi の path)が属する USB device。Linux は hidraw を持つ device(いちばん深い
/// もの)、Windows は HID の collection の祖先の instance ID と一致する device。無ければ理由を返す。
pub fn device_of_hid<'a>(
    devs: &'a [UsbDeviceInfo],
    hid_path: &str,
) -> Result<&'a UsbDeviceInfo, String> {
    #[cfg(target_os = "linux")]
    {
        // The node's own path in sysfs names every USB device it is under, the nearest last.
        let name = hid_path.trim_start_matches("/dev/");
        let real = std::fs::canonicalize(format!("/sys/class/hidraw/{name}"))
            .map_err(|e| format!("{hid_path} in sysfs: {e}"))?;
        real.iter()
            .rev()
            .find_map(|part| {
                devs.iter().find(|d| match &d.inner {
                    Inner::Nusb(n) => n.sysfs_path().file_name() == Some(part),
                    Inner::Replay(_) => false,
                })
            })
            .filter(|d| !d.is_hub())
            .ok_or_else(|| format!("no USB device lists {hid_path} in sysfs"))
    }
    #[cfg(windows)]
    {
        let up = ch32rv_usb_wch_win::DeviceInterface::from_path(hid_path)
            .ancestor_instance_ids(3)
            .map_err(|e| format!("its devnode's parents: {e}"))?;
        up.iter()
            .find_map(|id| {
                devs.iter().find(|d| {
                    d.windows_instance_id()
                        .is_some_and(|own| own.eq_ignore_ascii_case(id))
                })
            })
            .filter(|d| !d.is_hub())
            .ok_or_else(|| format!("no USB device is one of its parents ({})", up.join(" < ")))
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = (devs, hid_path);
        Err("this OS gives no way from a HID path to its USB device".to_owned())
    }
}

/// en: Enumerate all USB devices. Callers filter by VID/PID.
/// ja: 全 USB device を列挙する。VID/PID での絞り込みは呼び出し側で行う。
pub fn enumerate() -> Result<Vec<UsbDeviceInfo>, UsbError> {
    // Replay: present exactly the device recorded in the loaded fixture, no hardware scan.
    if let Some(dev) = crate::replay::device() {
        return Ok(vec![UsbDeviceInfo {
            inner: Inner::Replay(dev),
        }]);
    }
    if let Some(devs) = SNAPSHOT.with(|s| s.borrow().clone()) {
        return Ok(devs);
    }
    let devices = nusb::list_devices()
        .wait()
        .map_err(|e| UsbError::Enumerate(io::Error::from(e).to_string()))?;
    Ok(devices
        .map(|inner| UsbDeviceInfo {
            inner: Inner::Nusb(inner),
        })
        .collect())
}

thread_local! {
    static SNAPSHOT: std::cell::RefCell<Option<Vec<UsbDeviceInfo>>> =
        const { std::cell::RefCell::new(None) };
}

/// en: Run `f` with one enumeration standing in for every [`enumerate`] on this thread inside it.
/// A listing asks for the devices many times over (per probe kind, per probe connected), and each
/// enumeration reads every device's sysfs strings: with ~200 USB devices one Arduino `LIST` did 49
/// of them, 6-30 s against arduino-cli's 10 s. Only for read-mostly passes that take a few
/// seconds at most: a device that appears or re-enumerates meanwhile is not seen.
/// ja: `f` の中の(この thread の)`enumerate` を 1 回の列挙で済ませる。一覧は何度も列挙を求め、
/// 列挙は毎回全 device の sysfs の文字列を読む(USB 約 200 台で 1 回の LIST が 49 回、6〜30 秒)。
/// 数秒で終わる読み出し中心の処理だけに使う(その間に現れた device は見えない)。
pub fn with_one_enumeration<T>(f: impl FnOnce() -> T) -> T {
    if current_enumeration().is_some() {
        return f();
    }
    match enumerate() {
        Ok(devs) => with_enumeration(devs, f),
        Err(_) => f(),
    }
}

/// en: The enumeration [`with_one_enumeration`] holds on this thread, if any: handed to a thread a
/// listing spawns, so that its [`enumerate`] calls use it too (through [`with_enumeration`]).
/// ja: この thread の [`with_one_enumeration`] の列挙(あれば)。一覧が起こす thread に渡す。
pub fn current_enumeration() -> Option<Vec<UsbDeviceInfo>> {
    SNAPSHOT.with(|s| s.borrow().clone())
}

/// en: Run `f` with `devs` standing in for every [`enumerate`] on this thread inside it: the
/// [`current_enumeration`] of the thread that spawned this one. Same limits as [`with_one_enumeration`].
/// ja: `f` の中の(この thread の)`enumerate` を `devs` で済ませる(起こした側の thread の列挙)。
pub fn with_enumeration<T>(devs: Vec<UsbDeviceInfo>, f: impl FnOnce() -> T) -> T {
    let outer = SNAPSHOT.with(|s| s.borrow_mut().replace(devs));
    struct Restore(Option<Vec<UsbDeviceInfo>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let outer = self.0.take();
            SNAPSHOT.with(|s| *s.borrow_mut() = outer);
        }
    }
    let _restore = Restore(outer);
    f()
}

/// en: An opened device with one bulk OUT/IN endpoint pair and blocking transfers,
/// backed by nusb or (Windows fallback) the WCH stock driver. On the nusb path a timeout
/// cancels and drains the pending transfer so the host-side queue stays clean (same
/// discipline as probe-rs's nusb wrapper) - but the *device* may still be mid-stream, and
/// what it sends after the cancel surfaces as stale data in the next read on that endpoint.
/// Callers therefore size each request to finish well inside the timeout
/// (`WchLink::read_mem` in `ch32rv-wchlink` works in 16 KiB windows for exactly this reason)
/// rather than relying on the cancel to tidy up. The CH375 path has no timeout control
/// (the driver exposes none that is capture-verified) — transfers block, which is safe
/// under the request/reply pattern all callers use and rules out speculative reads there.
/// ja: open 済み device と bulk OUT/IN endpoint の組。backend は nusb または
/// (Windows フォールバックの)WCH 純正ドライバ。nusb 経路の timeout は転送を cancel
/// して排出し、endpoint に未完了転送を残さない。CH375 経路は timeout 制御なし
/// (検証済みの手段が無い)でブロックするが、全呼び出し元が request/reply パターンの
/// ため安全。
pub struct UsbInterface {
    backend: Backend,
    /// Raw command endpoint addresses `(out, in)`, recorded in `--capture` lines.
    cmd_eps: (u8, u8),
    /// Raw data endpoint addresses `(out, in)`; the conventional pair until
    /// [`UsbInterface::open_data_endpoints`] names them.
    data_eps: (u8, u8),
}

enum Backend {
    // en: boxed — the nusb endpoints make this variant much larger than Ch375
    Nusb(Box<NusbBackend>),
    #[cfg(windows)]
    Ch375(Ch375Backend),
    /// `--replay`: transfers are served from / matched against the loaded capture fixture.
    Replay,
}

struct NusbBackend {
    iface: nusb::Interface,
    out: nusb::Endpoint<Bulk, Out>,
    inp: nusb::Endpoint<Bulk, In>,
    data_out: Option<nusb::Endpoint<Bulk, Out>>,
    data_in: Option<nusb::Endpoint<Bulk, In>>,
}

#[cfg(windows)]
struct Ch375Backend {
    dev: ch32rv_usb_wch_win::Ch375Device,
    /// Command endpoint pair from [`UsbDeviceInfo::open_interface`].
    ep_out: u8,
    ep_in: u8,
    /// Data endpoint pair once opened: `(ep_out, ep_in)`. No claim needed on this path.
    data_eps: Option<(u8, u8)>,
}

#[cfg(windows)]
fn ch375_err(e: ch32rv_usb_wch_win::Ch375Error) -> UsbError {
    UsbError::Transfer(e.to_string())
}

impl UsbInterface {
    pub fn write(&mut self, data: &[u8], timeout: Duration) -> Result<usize, UsbError> {
        let r = match &mut self.backend {
            Backend::Nusb(b) => write_ep(&mut b.out, data, timeout),
            #[cfg(windows)]
            Backend::Ch375(b) => b
                .dev
                .write_pipe(b.ep_out, data)
                .map(|()| data.len())
                .map_err(ch375_err),
            Backend::Replay => {
                crate::replay::consume_write(crate::capture::Chan::Cmd, data);
                Ok(data.len())
            }
        };
        crate::capture::record(
            self.cmd_eps.0,
            crate::capture::Chan::Cmd,
            crate::capture::Dir::Out,
            data,
            r.is_ok(),
        );
        r
    }

    pub fn read(&mut self, buf: &mut [u8], timeout: Duration) -> Result<usize, UsbError> {
        let r = match &mut self.backend {
            Backend::Nusb(b) => read_ep(&mut b.inp, buf, timeout),
            #[cfg(windows)]
            Backend::Ch375(b) => b.dev.read_pipe(b.ep_in, buf).map_err(ch375_err),
            Backend::Replay => serve_replay_read(crate::capture::Chan::Cmd, buf),
        };
        let n = *r.as_ref().unwrap_or(&0);
        crate::capture::record(
            self.cmd_eps.1,
            crate::capture::Chan::Cmd,
            crate::capture::Dir::In,
            &buf[..n],
            r.is_ok(),
        );
        r
    }

    /// en: Open a second bulk endpoint pair (the WCH-Link flash data path, EP 0x02/0x82) on
    /// the same claimed interface. Idempotent.
    /// ja: 同じ interface 上に 2 つ目の bulk endpoint 組(WCH-Link の flash data 経路、
    /// EP 0x02/0x82)を開く。冪等。
    pub fn open_data_endpoints(&mut self, ep_out: u8, ep_in: u8) -> Result<(), UsbError> {
        self.data_eps = (ep_out, ep_in);
        match &mut self.backend {
            Backend::Nusb(b) => {
                if b.data_out.is_none() {
                    b.data_out = Some(
                        b.iface
                            .endpoint::<Bulk, Out>(ep_out)
                            .map_err(|_| UsbError::Endpoint(ep_out))?,
                    );
                }
                if b.data_in.is_none() {
                    b.data_in = Some(
                        b.iface
                            .endpoint::<Bulk, In>(ep_in)
                            .map_err(|_| UsbError::Endpoint(ep_in))?,
                    );
                }
            }
            #[cfg(windows)]
            Backend::Ch375(b) => {
                if b.data_eps.is_none() {
                    b.data_eps = Some((ep_out, ep_in));
                }
            }
            Backend::Replay => {}
        }
        Ok(())
    }

    /// Write to the data endpoint. Call [`Self::open_data_endpoints`] first.
    pub fn write_data(&mut self, data: &[u8], timeout: Duration) -> Result<usize, UsbError> {
        let r = match &mut self.backend {
            Backend::Nusb(b) => {
                let ep = b.data_out.as_mut().ok_or(UsbError::Endpoint(0x02))?;
                write_ep(ep, data, timeout)
            }
            #[cfg(windows)]
            Backend::Ch375(b) => {
                let (ep_out, _) = b.data_eps.ok_or(UsbError::Endpoint(0x02))?;
                b.dev
                    .write_pipe(ep_out, data)
                    .map(|()| data.len())
                    .map_err(ch375_err)
            }
            Backend::Replay => {
                crate::replay::consume_write(crate::capture::Chan::Data, data);
                Ok(data.len())
            }
        };
        crate::capture::record(
            self.data_eps.0,
            crate::capture::Chan::Data,
            crate::capture::Dir::Out,
            data,
            r.is_ok(),
        );
        r
    }

    /// Read from the data endpoint. Call [`Self::open_data_endpoints`] first.
    pub fn read_data(&mut self, buf: &mut [u8], timeout: Duration) -> Result<usize, UsbError> {
        let r = match &mut self.backend {
            Backend::Nusb(b) => {
                let ep = b.data_in.as_mut().ok_or(UsbError::Endpoint(0x82))?;
                read_ep(ep, buf, timeout)
            }
            #[cfg(windows)]
            Backend::Ch375(b) => {
                let (_, ep_in) = b.data_eps.ok_or(UsbError::Endpoint(0x82))?;
                b.dev.read_pipe(ep_in, buf).map_err(ch375_err)
            }
            Backend::Replay => serve_replay_read(crate::capture::Chan::Data, buf),
        };
        let n = *r.as_ref().unwrap_or(&0);
        crate::capture::record(
            self.data_eps.1,
            crate::capture::Chan::Data,
            crate::capture::Dir::In,
            &buf[..n],
            r.is_ok(),
        );
        r
    }
}

/// Serve one recorded IN transfer into `buf` (for the [`Backend::Replay`] path).
fn serve_replay_read(chan: crate::capture::Chan, buf: &mut [u8]) -> Result<usize, UsbError> {
    let bytes = crate::replay::serve_read(chan);
    let n = bytes.len().min(buf.len());
    buf[..n].copy_from_slice(&bytes[..n]);
    Ok(n)
}

fn write_ep(
    ep: &mut nusb::Endpoint<Bulk, Out>,
    data: &[u8],
    timeout: Duration,
) -> Result<usize, UsbError> {
    let mut buf = Buffer::new(data.len());
    buf.extend_from_slice(data);
    ep.submit(buf);
    let Some(completion) = ep.wait_next_complete(timeout) else {
        ep.cancel_all();
        let _ = ep.wait_next_complete(Duration::from_millis(100));
        return Err(UsbError::Timeout);
    };
    completion
        .status
        .map_err(|e| UsbError::Transfer(e.to_string()))?;
    Ok(completion.actual_len)
}

fn read_ep(
    ep: &mut nusb::Endpoint<Bulk, In>,
    buf: &mut [u8],
    timeout: Duration,
) -> Result<usize, UsbError> {
    let max_packet = ep.max_packet_size().max(1);
    let requested = buf.len().div_ceil(max_packet) * max_packet;
    ep.submit(Buffer::new(requested));
    let Some(completion) = ep.wait_next_complete(timeout) else {
        ep.cancel_all();
        let _ = ep.wait_next_complete(Duration::from_millis(100));
        return Err(UsbError::Timeout);
    };
    completion
        .status
        .map_err(|e| UsbError::Transfer(e.to_string()))?;
    let n = completion.actual_len;
    if n > buf.len() {
        return Err(UsbError::Transfer(format!(
            "device returned {n} bytes, buffer is {}",
            buf.len()
        )));
    }
    buf[..n].copy_from_slice(&completion.buffer[..n]);
    Ok(n)
}
