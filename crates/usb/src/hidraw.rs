//! en: Linux: the HID interfaces of the USB device at one position, read from its own sysfs
//! directory and nothing else. Listing every HID and USB device instead takes 0.3 s to over 1 s
//! on a machine with ~200 USB nodes, and a HID bootloader is looked for many times over while it
//! is awaited.
//! ja: Linux: ある位置の USB device の HID の口を、その device の sysfs だけから読む。全 device の
//! 列挙は USB の node が約 200 の PC で 0.3〜1 秒超かかり、bootloader を待つ間は何度も見るため。

use std::path::Path;

const DEVICES: &str = "/sys/bus/usb/devices";
const HIDRAW: &str = "/sys/class/hidraw";

/// One HID interface with a hidraw node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HidNode {
    pub vid: u16,
    pub pid: u16,
    pub serial: Option<String>,
    pub product: Option<String>,
    pub interface: u8,
    /// `/dev/hidrawN`.
    pub path: String,
    /// The HID report descriptor.
    pub descriptor: Vec<u8>,
}

impl HidNode {
    /// en: The usage page and usage of each top-level collection, as hidapi reports them.
    /// ja: 最上位の collection ごとの usage page と usage。
    pub fn usages(&self) -> Vec<(u16, u16)> {
        usages(&self.descriptor)
    }
}

/// The HID interfaces at `topology` (`<bus>-<ports>`) that have a hidraw node by now.
pub fn nodes_at(topology: &str) -> Vec<HidNode> {
    nodes_under(Path::new(DEVICES), topology)
}

/// en: Every hidraw node's HID interface with the position of its USB device (`None`: not on USB),
/// each from its own path in sysfs. ja: すべての hidraw の口と、その USB の位置(USB でなければ `None`)。
pub fn all() -> Vec<(Option<String>, HidNode)> {
    all_under(Path::new(HIDRAW))
}

/// `<usb device>/<topology>:<cfg>.<itf>/<bus>:<vid>:<pid>.<n>/hidraw/hidrawN`
fn all_under(class: &Path) -> Vec<(Option<String>, HidNode)> {
    entries(class)
        .iter()
        .filter_map(|link| {
            let node = link.canonicalize().ok()?;
            let hid = node.parent()?.parent()?;
            let name = |p: &Path| p.file_name().map(|n| n.to_string_lossy().into_owned());
            // The HID device's own name carries its IDs, whatever bus it is on.
            let ids = name(hid)?;
            let mut ids = ids
                .split([':', '.'])
                .skip(1)
                .map(|v| u16::from_str_radix(v, 16).ok());
            let (vid, pid) = (ids.next()??, ids.next()??);
            let itf = hid.parent()?;
            let usb = itf.parent().and_then(|d| Some((d, name(d)?)));
            let usb = usb.filter(|(_, t)| {
                name(itf).is_some_and(|i| {
                    i.strip_prefix(t.as_str())
                        .is_some_and(|r| r.starts_with(':'))
                })
            });
            let of_usb = |file: &str| usb.as_ref().and_then(|(d, _)| text(d, file));
            let found = HidNode {
                vid,
                pid,
                serial: of_usb("serial"),
                product: of_usb("product"),
                interface: hex(itf, "bInterfaceNumber").unwrap_or(0) as u8,
                path: format!("/dev/{}", name(&node)?),
                descriptor: std::fs::read(hid.join("report_descriptor")).ok()?,
            };
            Some((usb.map(|(_, t)| t), found))
        })
        .collect()
}

/// en: A hidraw node open for input and output reports, which are plain reads and writes. Feature
/// reports are ioctls and go through hidapi, whose first use lists every HID device (0.3 to 1 s on
/// a busy machine): too long for a listing of the OEP probes. ja: 入出力の report 用に開いた hidraw
/// (普通の read / write)。feature report は ioctl なので hidapi で(最初に全 HID を列挙するので遅い)。
pub struct HidFile(std::fs::File);

impl HidFile {
    pub fn open(path: &str) -> std::io::Result<HidFile> {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32)
            .open(path)
            .map(HidFile)
    }

    /// One output report, its report ID (0 for none) first.
    pub fn write(&self, report: &[u8]) -> std::io::Result<()> {
        use std::io::Write;
        let n = (&self.0).write(report)?;
        if n == report.len() {
            Ok(())
        } else {
            Err(std::io::Error::other(format!(
                "{n} of {} bytes of a HID report were taken",
                report.len()
            )))
        }
    }

    /// One input report into `buf`, waited for up to `timeout`: its length, 0 when none came.
    pub fn read_timeout(
        &self,
        buf: &mut [u8],
        timeout: std::time::Duration,
    ) -> std::io::Result<usize> {
        use rustix::event::{PollFd, PollFlags, Timespec, poll};
        use std::io::{ErrorKind, Read};
        let mut fds = [PollFd::new(&self.0, PollFlags::IN)];
        let wait = Timespec::try_from(timeout).map_err(std::io::Error::other)?;
        match poll(&mut fds, Some(&wait)) {
            Ok(0) | Err(rustix::io::Errno::INTR) => return Ok(0),
            Ok(_) => {}
            Err(e) => return Err(e.into()),
        }
        if !fds[0].revents().contains(PollFlags::IN) {
            return Err(std::io::Error::other("the HID device is gone"));
        }
        match (&self.0).read(buf) {
            Err(e) if e.kind() == ErrorKind::WouldBlock => Ok(0),
            r => r,
        }
    }
}

/// Whether a USB device is at `topology`.
pub fn device_at(topology: &str) -> bool {
    Path::new(DEVICES).join(topology).join("idVendor").exists()
}

/// Whether the device at `topology` has a DFU run-time interface (class fe, subclass 01, protocol 01).
pub fn dfu_runtime_at(topology: &str) -> bool {
    let dir = Path::new(DEVICES).join(topology);
    interfaces(&dir, topology).iter().any(|i| {
        [
            "bInterfaceClass",
            "bInterfaceSubClass",
            "bInterfaceProtocol",
        ]
        .map(|n| hex(i, n))
            == [Some(0xfe), Some(1), Some(1)]
    })
}

fn text(dir: &Path, name: &str) -> Option<String> {
    let v = std::fs::read_to_string(dir.join(name)).ok()?;
    Some(v.trim().to_owned())
}

fn hex(dir: &Path, name: &str) -> Option<u16> {
    u16::from_str_radix(&text(dir, name)?, 16).ok()
}

fn entries(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut v: Vec<_> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .collect();
    v.sort();
    v
}

/// The directories in `dir`, links left out (`driver`, `subsystem`).
fn subdirs(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut v: Vec<_> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .collect();
    v.sort();
    v
}

/// en: The `/dev` nodes of `class` under the USB device whose sysfs directory is `device`, sorted:
/// `<interface>/<class>/<node>` (CDC) or one directory deeper (a USB-UART bridge's `ttyUSB0/`, a
/// HID device's). Reading `/sys/class/<class>` instead takes one lookup for each of a machine's
/// ~140 ttys, and a listing asks this many times over. ja: sysfs の `device` の下の `class` の node。
/// `/sys/class/<class>` から探すと PC の約 140 の tty を 1 つずつ見ることになるので、下だけを見る。
pub(crate) fn class_nodes(device: &Path, class: &str) -> Vec<String> {
    let Some(topology) = device.file_name().map(|n| n.to_string_lossy()) else {
        return Vec::new();
    };
    let mut nodes: Vec<String> = interfaces(device, &topology)
        .iter()
        .flat_map(|itf| subdirs(itf))
        .flat_map(|d| {
            if d.file_name().is_some_and(|n| n == class) {
                subdirs(&d)
            } else {
                subdirs(&d.join(class))
            }
        })
        .filter_map(|n| Some(format!("/dev/{}", n.file_name()?.to_string_lossy())))
        .collect();
    nodes.sort();
    nodes
}

/// The interface directories, `<topology>:<configuration>.<interface>`.
fn interfaces(dir: &Path, topology: &str) -> Vec<std::path::PathBuf> {
    let own = format!("{topology}:");
    let mut v = entries(dir);
    v.retain(|p| {
        p.file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with(&own))
    });
    v
}

/// `<topology>/<topology>:<cfg>.<itf>/<hid device>/{report_descriptor,hidraw/hidrawN}`
fn nodes_under(devices: &Path, topology: &str) -> Vec<HidNode> {
    let dir = devices.join(topology);
    let (Some(vid), Some(pid)) = (hex(&dir, "idVendor"), hex(&dir, "idProduct")) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for itf in interfaces(&dir, topology) {
        for hid in subdirs(&itf) {
            for node in subdirs(&hid.join("hidraw")) {
                let (Some(name), Ok(descriptor)) = (
                    node.file_name().map(|n| n.to_string_lossy().into_owned()),
                    std::fs::read(hid.join("report_descriptor")),
                ) else {
                    continue;
                };
                out.push(HidNode {
                    vid,
                    pid,
                    serial: text(&dir, "serial"),
                    product: text(&dir, "product"),
                    interface: hex(&itf, "bInterfaceNumber").unwrap_or(0) as u8,
                    path: format!("/dev/{name}"),
                    descriptor,
                });
            }
        }
    }
    out
}

/// en: The usage of each top-level collection of a report descriptor (short items; long ones are
/// skipped). ja: 報告記述子の最上位の collection ごとの usage。
fn usages(desc: &[u8]) -> Vec<(u16, u16)> {
    let (mut out, mut page, mut usage, mut depth) = (Vec::new(), 0u16, None, 0u32);
    let mut i = 0;
    while i < desc.len() {
        let prefix = desc[i];
        if prefix == 0xfe {
            i += 3 + usize::from(desc.get(i + 1).copied().unwrap_or(0));
            continue;
        }
        let size = [0, 1, 2, 4][usize::from(prefix & 3)];
        let data = desc.get(i + 1..i + 1 + size).unwrap_or(&[]);
        let value = data.iter().rev().fold(0u32, |v, &b| v << 8 | u32::from(b));
        match prefix & 0xfc {
            0x04 => page = value as u16,
            // The first usage names the collection; a four-byte one carries its page.
            0x08 if usage.is_none() => {
                usage = Some(if size == 4 {
                    ((value >> 16) as u16, value as u16)
                } else {
                    (page, value as u16)
                });
            }
            0xa0 => {
                if depth == 0 {
                    out.push(usage.unwrap_or((page, 0)));
                }
                depth += 1;
                usage = None;
            }
            0xc0 => {
                depth = depth.saturating_sub(1);
                usage = None;
            }
            // Input, output, feature: the local items end here.
            0x80 | 0x90 | 0xb0 => usage = None,
            _ => {}
        }
        i += 1 + size;
    }
    out
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    /// ArduinoCore-CH32RV's SerialSoftUSB, from a board's sysfs.
    const SERIAL: [u8; 27] = [
        0x06, 0x32, 0xff, 0x09, 0x52, 0xa1, 0x01, 0x15, 0x00, 0x26, 0xff, 0x00, 0x75, 0x08, 0x95,
        0x08, 0x09, 0x02, 0x81, 0x02, 0x95, 0x40, 0x09, 0x04, 0xb1, 0x02, 0xc0,
    ];

    #[test]
    fn usages_of_the_top_level() {
        assert_eq!(usages(&SERIAL), [(0xff32, 0x52)]);
        // A keyboard and a mouse in one descriptor, the mouse with a collection inside.
        let two = [
            0x05, 0x01, 0x09, 0x06, 0xa1, 0x01, 0x05, 0x07, 0x81, 0x02, 0xc0, 0x05, 0x01, 0x09,
            0x02, 0xa1, 0x01, 0x09, 0x01, 0xa1, 0x00, 0x81, 0x02, 0xc0, 0xc0,
        ];
        assert_eq!(usages(&two), [(1, 6), (1, 2)]);
        // The page in the usage itself; cut short.
        assert_eq!(
            usages(&[0x0b, 0x52, 0x00, 0x32, 0xff, 0xa1, 0x01]),
            [(0xff32, 0x52)]
        );
        assert_eq!(usages(&[0x06, 0x32]), []);
    }

    #[test]
    fn nodes_of_one_position() {
        let root = std::env::temp_dir().join(format!("ch32rv-hidraw-{}", std::process::id()));
        let put = |path: &str, bytes: &[u8]| {
            let p = root.join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, bytes).unwrap();
        };
        put("3-2.4/idVendor", b"1209\n");
        put("3-2.4/idProduct", b"b803\n");
        put("3-2.4/product", b"boot\n");
        put("3-2.4/3-2.4:1.1/bInterfaceNumber", b"01\n");
        put(
            "3-2.4/3-2.4:1.1/0003:1209:B803.0007/report_descriptor",
            &SERIAL,
        );
        // Enumerated, but with no hidraw node yet.
        assert_eq!(nodes_under(&root, "3-2.4"), []);
        put(
            "3-2.4/3-2.4:1.1/0003:1209:B803.0007/hidraw/hidraw9/dev",
            b"",
        );
        // A device behind it is not at its position.
        put("3-2.4/3-2.4.1/3-2.4.1:1.0/x/hidraw/hidraw3/dev", b"");
        let v = nodes_under(&root, "3-2.4");
        assert_eq!(v.len(), 1);
        assert_eq!(
            (v[0].vid, v[0].pid, v[0].interface, v[0].path.as_str()),
            (0x1209, 0xb803, 1, "/dev/hidraw9")
        );
        assert_eq!(v[0].product.as_deref(), Some("boot"));
        assert_eq!(v[0].serial, None);
        assert_eq!(nodes_under(&root, "3-2"), []);
        // The class nodes: a CDC's, a bridge's and a HID's, not those of the device behind.
        put("3-2.4/3-2.4:1.2/tty/ttyACM12/dev", b"");
        put("3-2.4/3-2.4:1.0/ttyUSB3/tty/ttyUSB3/dev", b"");
        put("3-2.4/3-2.4.1/3-2.4.1:1.0/tty/ttyACM1/dev", b"");
        let device = root.join("3-2.4");
        assert_eq!(
            class_nodes(&device, "tty"),
            ["/dev/ttyACM12", "/dev/ttyUSB3"]
        );
        assert_eq!(class_nodes(&device, "hidraw"), ["/dev/hidraw9"]);
        // The same from the class directory, and a HID device that is not on USB.
        put(
            "virtual/uhid/0003:32FF:0052.0009/report_descriptor",
            &SERIAL,
        );
        put("virtual/uhid/0003:32FF:0052.0009/hidraw/hidraw4/dev", b"");
        let class = root.join("class");
        std::fs::create_dir_all(&class).unwrap();
        for (n, to) in [
            ("hidraw4", "virtual/uhid/0003:32FF:0052.0009/hidraw/hidraw4"),
            (
                "hidraw9",
                "3-2.4/3-2.4:1.1/0003:1209:B803.0007/hidraw/hidraw9",
            ),
        ] {
            std::os::unix::fs::symlink(root.join(to), class.join(n)).unwrap();
        }
        let all = all_under(&class);
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].0, None);
        assert_eq!((all[0].1.vid, all[0].1.pid), (0x32ff, 0x52));
        assert_eq!(all[1], (Some("3-2.4".to_owned()), v[0].clone()));
        std::fs::remove_dir_all(root).unwrap();
    }
}
