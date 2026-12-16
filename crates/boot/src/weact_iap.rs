//! en: WeAct's IAP bootloader on the CH32H417 Logic Analyzer V2 (`1a86:fe17`): three application
//! slots of 304 KiB at 0x08006000 / 0x08052000 / 0x0809E000, the bootloader itself below them
//! (0x08000000..0x08005FFF) and its settings above (0x080EA000..0x080EFFFF). 64-byte reports
//! without a report ID on interrupt EP 0x02 / 0x82 (hidapi on Windows / macOS; on Linux usbhid
//! does not bind, so the endpoints directly). A reply that starts `00 00` is success.
//! The protocol is taken from WeAct's upgrade tool (github.com/WeActStudio/
//! CH32H417_LogicAnalyzer_Upgrade, `iapworker.cpp` / `iapctl.cpp`) and measured on a board:
//! - 0x81 erase `[0x81, 0, base LE32]` (a slot base; up to 10 s for the reply);
//! - 0x80 program `[0x80, n, data(n <= 62)]` from the erased base on, then `[0x80, 0]` (no reply);
//! - 0x82 verify `[0x82, n(<= 56), addr LE32, data]`: the address field is ignored, the read
//!   position runs on from the erased base, so verify belongs to the same erase - program pass;
//! - 0x83 end: the written slot becomes the boot slot and the chip resets (rarely a reply);
//! - 0x85 reboot into the boot slot; 0x86 `[0x86, 1, slot]` make a slot the boot slot and run it
//!   (an empty one is refused).
//!
//! The tool pads an image with 0xFF to an 8 KiB flash page: the bootloader flushes its tail
//! buffer only on the first verify after a reset otherwise.
//! ja: WeAct の CH32H417 ロジアナ V2 の IAP(`1a86:fe17`)。304 KiB のスロット 3 つ、IAP は下、
//! 設定は上。64 バイトの report(report ID 無し)を割り込み EP 0x02 / 0x82 で。応答の先頭
//! `00 00` が成功。照合の番地の欄は無視され、読み位置は消去の番地から進む(消去→書く→照合を
//! 1 回の流れで)。像は 8 KiB まで 0xFF で埋める(公式ツールと同じ。末尾の取りこぼしを避ける)。

use std::time::Duration;

use ch32rv_usb::UsbDeviceInfo;
use ch32rv_usb::interrupt::InterruptPipe;
use thiserror::Error;

/// The bootloader's USB ID.
pub const IAP_ID: (u16, u16) = (0x1a86, 0xfe17);
/// WeAct's logic analyzer application (slot 0): enters the IAP on `[0xAE, 0, ...]` to bulk EP1 OUT.
pub const LA_APP_ID: (u16, u16) = (0x1a86, 0x5537);
/// WeAct's USB-UART + DAP application (slot 1): enters the IAP when its CDC port is opened at
/// [`DAP_APP_ENTRY_BAUD`].
pub const DAP_APP_ID: (u16, u16) = (0x1a86, 0x5540);
/// The baud rate that asks the USB-UART + DAP application for the IAP.
pub const DAP_APP_ENTRY_BAUD: u32 = 2048;
/// The logic analyzer application's request for the IAP (bulk EP1 OUT, 64 bytes).
pub const LA_APP_ENTER_IAP: u8 = 0xae;

/// The application slots' bases.
pub const SLOT_BASES: [u32; 3] = [0x0800_6000, 0x0805_2000, 0x0809_e000];
/// One slot's size (304 KiB).
pub const SLOT_SIZE: u32 = 0x4_c000;
/// The flash page the image is padded to.
pub const PAGE: usize = 8192;

const REPORT: usize = 64;
const PROGRAM_MAX: usize = 62;
const VERIFY_MAX: usize = 56;
const REPLY: Duration = Duration::from_millis(1000);
const ERASE_REPLY: Duration = Duration::from_secs(10);

const CMD_PROGRAM: u8 = 0x80;
const CMD_ERASE: u8 = 0x81;
const CMD_VERIFY: u8 = 0x82;
const CMD_END: u8 = 0x83;
const CMD_REBOOT: u8 = 0x85;
const CMD_SELECT: u8 = 0x86;

#[derive(Debug, Error)]
pub enum IapError {
    #[error("{0}")]
    Usb(#[from] ch32rv_usb::UsbError),
    #[error("HID: {0}")]
    Hid(String),
    #[error("the IAP bootloader did not answer {0}")]
    NoAnswer(String),
    #[error("the IAP bootloader refused {what} (reply {reply})")]
    Refused { what: String, reply: String },
}

/// en: How the 64-byte reports travel: the endpoints (Linux) or hidapi (Windows / macOS).
/// ja: 64 バイトの report の通り道。endpoint(Linux)か hidapi(Windows / macOS)。
pub trait Link {
    fn send(&mut self, report: &[u8; REPORT]) -> Result<(), IapError>;
    /// One reply, `None` when nothing came within `timeout`.
    fn recv(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>, IapError>;
}

impl Link for InterruptPipe {
    fn send(&mut self, report: &[u8; REPORT]) -> Result<(), IapError> {
        Ok(self.write(report, Duration::from_secs(1))?)
    }
    fn recv(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>, IapError> {
        Ok(self.read(REPORT, timeout)?)
    }
}

struct HidLink(hidapi::HidDevice);

impl Link for HidLink {
    fn send(&mut self, report: &[u8; REPORT]) -> Result<(), IapError> {
        let mut b = [0u8; REPORT + 1];
        b[1..].copy_from_slice(report);
        self.0
            .write(&b)
            .map(|_| ())
            .map_err(|e| IapError::Hid(e.to_string()))
    }
    fn recv(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>, IapError> {
        let mut b = [0u8; REPORT + 1];
        let ms = i32::try_from(timeout.as_millis()).unwrap_or(i32::MAX);
        let n = self
            .0
            .read_timeout(&mut b, ms)
            .map_err(|e| IapError::Hid(e.to_string()))?;
        // A backend that hands the report ID (0) back in front: drop it.
        Ok(match n {
            0 => None,
            n if n > REPORT => Some(b[1..n].to_vec()),
            n => Some(b[..n].to_vec()),
        })
    }
}

/// en: Open the bootloader `dev` is: its endpoints first on Linux (no hidraw there), hidapi
/// first elsewhere (the HID driver owns the interface), the other as the fallback.
/// ja: bootloader を開く。Linux は endpoint、ほかは hidapi を先に、もう一方を次に。
pub fn open(dev: &UsbDeviceInfo) -> Result<Box<dyn Link>, IapError> {
    let pipe = || -> Result<Box<dyn Link>, IapError> {
        Ok(Box::new(InterruptPipe::open(dev, 0, 0x02, 0x82)?))
    };
    let hid = || -> Result<Box<dyn Link>, IapError> { Ok(Box::new(open_hid(dev)?)) };
    if cfg!(target_os = "linux") {
        pipe().or_else(|e| hid().map_err(|_| e))
    } else {
        hid().or_else(|e| pipe().map_err(|_| e))
    }
}

fn open_hid(dev: &UsbDeviceInfo) -> Result<HidLink, IapError> {
    let api = hidapi::HidApi::new().map_err(|e| IapError::Hid(e.to_string()))?;
    let devs = ch32rv_usb::enumerate().unwrap_or_default();
    let ours: Vec<&hidapi::DeviceInfo> = api
        .device_list()
        .filter(|d| (d.vendor_id(), d.product_id()) == IAP_ID)
        .collect();
    // By position where the OS tells it (Linux, Windows), else the only one.
    let at = ours.iter().find(|d| {
        ch32rv_usb::device_of_hid(&devs, &d.path().to_string_lossy())
            .is_ok_and(|u| u.topology() == dev.topology())
    });
    let pick = match (at, ours.len()) {
        (Some(d), _) => d,
        (None, 1) => &ours[0],
        (None, 0) => return Err(IapError::Hid("no HID node for 1a86:fe17".into())),
        (None, n) => {
            return Err(IapError::Hid(format!(
                "{n} IAP bootloaders and no way to tell which is topology:{}",
                dev.topology()
            )));
        }
    };
    pick.open_device(&api)
        .map(HidLink)
        .map_err(|e| IapError::Hid(e.to_string()))
}

/// The slot whose base `addr` is.
pub fn slot_of_base(addr: u32) -> Option<u8> {
    SLOT_BASES.iter().position(|b| *b == addr).map(|s| s as u8)
}

/// `image` padded with 0xFF to a whole [`PAGE`].
pub fn pad(image: &[u8]) -> Vec<u8> {
    let mut v = image.to_vec();
    v.resize(image.len().div_ceil(PAGE) * PAGE, 0xff);
    v
}

/// What a slot write did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Written {
    pub slot: u8,
    pub base: u32,
    /// Bytes written (the image padded to a page).
    pub bytes: usize,
}

/// Which phase a progress call is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Erase,
    Program,
    Verify,
}

fn hex2(r: &[u8]) -> String {
    r.iter()
        .take(4)
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// en: One command and its reply, which must start `00 00`. ja: 命令 1 つと応答(先頭 `00 00`)。
fn ask(
    link: &mut dyn Link,
    report: &[u8; REPORT],
    timeout: Duration,
    what: impl Fn() -> String,
) -> Result<(), IapError> {
    link.send(report)?;
    match link.recv(timeout)? {
        Some(r) if r.len() >= 2 && r[0] == 0 && r[1] == 0 => Ok(()),
        Some(r) => Err(IapError::Refused {
            what: what(),
            reply: hex2(&r),
        }),
        None => Err(IapError::NoAnswer(what())),
    }
}

fn report(head: &[u8], data: &[u8]) -> [u8; REPORT] {
    let mut r = [0u8; REPORT];
    r[..head.len()].copy_from_slice(head);
    r[head.len()..head.len() + data.len()].copy_from_slice(data);
    r
}

/// en: Erase `slot`, program `image` (padded to a page) and verify it in the same pass; then, with
/// `activate`, end (0x83: the slot becomes the boot slot and runs). Without it the chip stays in
/// the bootloader. `progress(phase, done, total)` in bytes.
/// ja: スロットを消し、像(page まで埋める)を書き、同じ流れで照合する。`activate` なら 0x83 で
/// 終える(書いたスロットが起動スロットになって走る)。無ければ bootloader に残る。
pub fn write_slot(
    link: &mut dyn Link,
    slot: u8,
    image: &[u8],
    activate: bool,
    progress: &mut dyn FnMut(Phase, usize, usize),
) -> Result<Written, IapError> {
    let base = SLOT_BASES[usize::from(slot)];
    let data = pad(image);
    assert!(data.len() <= SLOT_SIZE as usize, "image larger than a slot");
    let total = data.len();
    progress(Phase::Erase, 0, total);
    ask(
        link,
        &report(&[CMD_ERASE, 0], &base.to_le_bytes()),
        ERASE_REPLY,
        || format!("erasing slot {slot} (0x{base:08x})"),
    )?;
    let mut done = 0;
    for c in data.chunks(PROGRAM_MAX) {
        ask(
            link,
            &report(&[CMD_PROGRAM, c.len() as u8], c),
            REPLY,
            || format!("programming at 0x{:08x}", base + done as u32),
        )?;
        done += c.len();
        progress(Phase::Program, done, total);
    }
    // The end of the data: no reply.
    link.send(&report(&[CMD_PROGRAM, 0], &[]))?;
    let mut done = 0;
    for c in data.chunks(VERIFY_MAX) {
        let addr = base + done as u32;
        let mut head = vec![CMD_VERIFY, c.len() as u8];
        head.extend_from_slice(&addr.to_le_bytes());
        ask(link, &report(&head, c), REPLY, || {
            format!("verifying at 0x{addr:08x}")
        })?;
        done += c.len();
        progress(Phase::Verify, done, total);
    }
    if activate {
        // The chip resets at once: a reply is rare and not waited for long.
        link.send(&report(&[CMD_END, 0], &[]))?;
        let _ = link.recv(Duration::from_millis(500));
    }
    Ok(Written {
        slot,
        base,
        bytes: total,
    })
}

/// en: Make `slot` the boot slot and run it (0x86; an empty slot is refused).
/// ja: スロットを起動スロットにして走らせる(空のスロットは断られる)。
pub fn select(link: &mut dyn Link, slot: u8) -> Result<(), IapError> {
    ask(
        link,
        &report(&[CMD_SELECT, 1, slot], &[]),
        REPLY * 2,
        || format!("selecting slot {slot} (is it empty?)"),
    )
}

/// Reboot into the boot slot (0x85).
pub fn reboot(link: &mut dyn Link) -> Result<(), IapError> {
    ask(link, &report(&[CMD_REBOOT, 0], &[]), REPLY * 2, || {
        "the reboot".to_owned()
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// A bootloader that answers `00 00` to everything but the program end, and logs the reports.
    struct Fake {
        sent: Vec<[u8; REPORT]>,
        refuse: Option<u8>,
    }

    impl Link for Fake {
        fn send(&mut self, r: &[u8; REPORT]) -> Result<(), IapError> {
            self.sent.push(*r);
            Ok(())
        }
        fn recv(&mut self, _: Duration) -> Result<Option<Vec<u8>>, IapError> {
            let last = self.sent.last().unwrap();
            if self.refuse == Some(last[0]) {
                return Ok(Some(vec![0, 7]));
            }
            Ok(Some(vec![0; REPORT]))
        }
    }

    #[test]
    fn slots_and_padding() {
        assert_eq!(slot_of_base(0x0809_e000), Some(2));
        assert_eq!(slot_of_base(0x0800_0000), None);
        assert_eq!(SLOT_BASES[2] + SLOT_SIZE, 0x080e_a000);
        assert_eq!(pad(&[1; 100]).len(), PAGE);
        assert_eq!(pad(&[1; PAGE]).len(), PAGE);
        assert_eq!(pad(&[1; PAGE + 1]).len(), 2 * PAGE);
    }

    #[test]
    fn write_slot_sequence() {
        let mut f = Fake {
            sent: Vec::new(),
            refuse: None,
        };
        let img: Vec<u8> = (0..200u8).collect();
        let w = write_slot(&mut f, 2, &img, true, &mut |_, _, _| {}).unwrap();
        assert_eq!(w.bytes, PAGE);
        assert_eq!(&f.sent[0][..6], &[0x81, 0, 0x00, 0xe0, 0x09, 0x08]);
        assert_eq!(&f.sent[1][..4], &[0x80, 62, 0, 1]);
        let programs = PAGE.div_ceil(62);
        // 8192 = 132 x 62 + 8: the last program report carries 8 bytes.
        assert_eq!(programs, 133);
        assert_eq!(&f.sent[programs][..2], &[0x80, 8]);
        assert_eq!(&f.sent[programs + 1][..2], &[0x80, 0]);
        let v = &f.sent[programs + 2];
        assert_eq!(&v[..7], &[0x82, 56, 0x00, 0xe0, 0x09, 0x08, 0]);
        let verifies = PAGE.div_ceil(56);
        assert_eq!(&f.sent[programs + 2 + verifies][..2], &[0x83, 0]);
        assert_eq!(f.sent.len(), programs + verifies + 3);
    }

    #[test]
    fn refusal_and_no_activate() {
        let mut f = Fake {
            sent: Vec::new(),
            refuse: Some(CMD_VERIFY),
        };
        let e = write_slot(&mut f, 0, &[0; 10], true, &mut |_, _, _| {}).unwrap_err();
        assert!(matches!(e, IapError::Refused { .. }), "{e}");
        let mut f = Fake {
            sent: Vec::new(),
            refuse: None,
        };
        write_slot(&mut f, 1, &[0; 10], false, &mut |_, _, _| {}).unwrap();
        assert_ne!(f.sent.last().unwrap()[0], CMD_END);
    }
}
