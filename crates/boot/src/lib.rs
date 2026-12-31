//! Clients for custom bootloaders.
//!
//! The first implemented route is the rv003usb/UIAPduino HID scratchpad
//! bootloader (`1209:b003`, UIAPduino `1209:b803`). The bootloader accepts a
//! 128-byte HID feature report containing a small RISC-V stub and executes it.

pub mod espota;
pub mod ota_udp;
pub mod weact_iap;

use std::thread;
use std::time::Duration;

use hidapi::{HidApi, HidDevice};
use thiserror::Error;

pub const DEFAULT_HID_IDS: [(u16, u16); 2] = [(0x1209, 0xb803), (0x1209, 0xb003)];

/// en: The rv003usb bootloader's HID top-level collection (its own, the UIAPduino's and a board's
/// built with a development VID:PID alike): Usage Page Generic Desktop (0x01), Usage 0xff.
/// ja: rv003usb 系 bootloader の HID の最上位(Generic Desktop 0x01、Usage 0xff)。
pub const BOOTLOADER_USAGE: (u16, u16) = (0x0001, 0x00ff);

/// en: Whether a HID interface is an rv003usb bootloader by its report descriptor: the top-level
/// collection [`BOOTLOADER_USAGE`] holding a feature report with ID 0xaa (the 127-byte
/// scratchpad), so the VID:PID table is not the only way to know one. Where the descriptor can be
/// read without opening the device (Linux sysfs) the 0xaa feature is checked too; elsewhere the
/// top-level usage decides.
/// ja: 報告記述子で rv003usb 系の bootloader か。最上位が [`BOOTLOADER_USAGE`] で、report ID 0xaa の
/// Feature を持つこと(VID:PID の表だけに頼らない)。開かずに記述子を読める Linux は 0xaa も確かめる。
pub fn is_bootloader_descriptor(usage_page: u16, usage: u16, path: &std::ffi::CStr) -> bool {
    if (usage_page, usage) != BOOTLOADER_USAGE {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        let node = path.to_string_lossy();
        if let Some(name) = node.strip_prefix("/dev/")
            && let Ok(d) =
                std::fs::read(format!("/sys/class/hidraw/{name}/device/report_descriptor"))
        {
            return has_feature_id(&d, REPORT_ID);
        }
    }
    let _ = path;
    true
}

/// The same for an interface read from Linux's sysfs.
#[cfg(target_os = "linux")]
pub fn is_bootloader_node(n: &ch32rv_usb::hidraw::HidNode) -> bool {
    n.usages().contains(&BOOTLOADER_USAGE) && has_feature_id(&n.descriptor, REPORT_ID)
}

/// en: Whether a HID report descriptor declares a Feature main item while Report ID is `id`
/// (short items only; long items are skipped).
/// ja: 記述子に Report ID `id` の Feature があるか(短い item だけを読む)。
pub fn has_feature_id(desc: &[u8], id: u8) -> bool {
    let mut i = 0;
    let mut report_id = 0u8;
    while i < desc.len() {
        let prefix = desc[i];
        if prefix == 0xfe {
            // Long item: size in the next byte.
            let len = desc.get(i + 1).copied().unwrap_or(0) as usize;
            i += 3 + len;
            continue;
        }
        let size = match prefix & 0x03 {
            3 => 4,
            n => n as usize,
        };
        let data = desc.get(i + 1..i + 1 + size).unwrap_or(&[]);
        match prefix & 0xfc {
            0x84 => report_id = data.first().copied().unwrap_or(0),
            0xb0 if report_id == id => return true,
            _ => {}
        }
        i += 1 + size;
    }
    false
}

/// en: Linux: open the HID interface at the USB position `topology` that `pick` takes; `None` when
/// none is there. The first use in a process takes 0.3 to 1 s (hidapi lists every HID device each
/// time an API is made, so one is made and kept), and a board that restarts meanwhile comes back
/// with the same `/dev/hidrawN` as something else: the position is read again before the open and
/// after it.
/// ja: Linux: その位置の HID の口のうち `pick` が選ぶものを開く。居なければ `None`。hidapi は API を
/// 作るたびに全 HID を列挙して 0.3〜1 秒かかる(作るのは process に 1 つ)。その間に再起動したボードは、
/// 同じ `/dev/hidrawN` で別のものとして戻るので、開く直前と直後に位置を見直す。
#[cfg(target_os = "linux")]
pub fn open_hid_at(
    topology: &str,
    pick: impl Fn(&ch32rv_usb::hidraw::HidNode) -> bool,
) -> Option<(ch32rv_usb::hidraw::HidNode, Result<HidDevice, String>)> {
    let look = || {
        ch32rv_usb::hidraw::nodes_at(topology)
            .into_iter()
            .find(&pick)
    };
    look()?;
    let api = kept_hid_api();
    let node = look()?;
    let opened = api.and_then(|api| {
        let path = std::ffi::CString::new(node.path.as_str()).map_err(|e| e.to_string())?;
        api.open_path(&path).map_err(|e| e.to_string())
    });
    (look().as_ref() == Some(&node)).then_some((node, opened))
}

/// en: A hidapi context with the HID interfaces as they are now; every listing in this tool goes
/// through here. On macOS hidapi's one device manager belongs to the run loop of the thread that
/// first used it: once that thread had ended, the next listing touched a freed run loop and the
/// process died (SIGTRAP in `CFRunLoopAddSource`, 5 of 23 `arduino discovery` runs, macOS 26.6).
/// So one thread that never ends makes every listing there, one at a time.
/// ja: 今の HID の口の一覧を持つ hidapi。macOS の hidapi は、最初に使ったスレッドの run loop に結び付く
/// ので、そのスレッドが終わった後の列挙で落ちた。macOS では終わらない 1 本のスレッドが順に列挙する。
#[allow(clippy::disallowed_methods)]
pub fn hid_api() -> Result<HidApi, String> {
    #[cfg(target_os = "macos")]
    {
        listed_on_one_thread()
    }
    #[cfg(not(target_os = "macos"))]
    {
        HidApi::new().map_err(|e| e.to_string())
    }
}

/// See [`hid_api`]. Built for the tests everywhere, used on macOS.
#[cfg(any(target_os = "macos", test))]
#[allow(clippy::disallowed_methods)]
fn listed_on_one_thread() -> Result<HidApi, String> {
    use std::sync::{Mutex, mpsc};
    type Answer = mpsc::Sender<Result<HidApi, String>>;
    static ASK: Mutex<Option<mpsc::Sender<Answer>>> = Mutex::new(None);
    let (say, hear) = mpsc::channel();
    {
        let mut ask = ASK.lock().unwrap_or_else(|e| e.into_inner());
        let to = match &*ask {
            Some(to) => to,
            None => {
                let (to, asked) = mpsc::channel::<Answer>();
                thread::Builder::new()
                    .name("hidapi".to_owned())
                    .spawn(move || {
                        // The sender is a static: this loop never ends.
                        for say in asked {
                            let _ = say.send(HidApi::new().map_err(|e| e.to_string()));
                        }
                    })
                    .map_err(|e| format!("no thread for the HID listing: {e}"))?;
                ask.insert(to)
            }
        };
        to.send(say)
            .map_err(|_| "the HID listing's thread ended".to_owned())?;
    }
    hear.recv()
        .map_err(|_| "the HID listing's thread ended".to_owned())?
}

/// The process's one hidapi API: one thread makes it, and the others wait for it.
#[cfg(target_os = "linux")]
fn kept_hid_api() -> Result<&'static HidApi, String> {
    static API: std::sync::OnceLock<HidApi> = std::sync::OnceLock::new();
    static MAKING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    if let Some(api) = API.get() {
        return Ok(api);
    }
    let _making = MAKING.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(api) = API.get() {
        return Ok(api);
    }
    let new = hid_api()?;
    Ok(API.get_or_init(|| new))
}

pub const V003_FLASH_BASE: u32 = 0x0800_0000;
pub const V003_FLASH_SIZE: usize = 16 * 1024;
const SECTOR_SIZE: usize = 64;
const REPORT_SIZE: usize = 128;
const REPORT_ID: u8 = 0xaa;

const FLASH_KEYR: u32 = 0x4002_2004;
const FLASH_OBKEYR: u32 = 0x4002_2008;
const FLASH_STATR: u32 = 0x4002_200c;
const FLASH_CTLR: u32 = 0x4002_2010;
const FLASH_ADDR: u32 = 0x4002_2014;
const FLASH_OBR: u32 = 0x4002_201c;
const FLASH_MODEKEYR: u32 = 0x4002_2024;

const CTLR_PAGE_PG: u32 = 0x0001_0000;
const CTLR_PAGE_ER: u32 = 0x0002_0000;
const CTLR_BUF_RST: u32 = 0x0008_0000;
const CTLR_START: u32 = 0x0000_0040;

const HALT_WAIT: &[u8] = &[0x81, 0x46, 0x94, 0xc1, 0xfd, 0x56, 0x14, 0xc1, 0x82, 0x80];

const WORD_READ: &[u8] = &[
    0x23, 0xa0, 0x05, 0x00, 0x13, 0x07, 0x45, 0x03, 0x0c, 0x43, 0x50, 0x43, 0x2e, 0x96, 0x21, 0x07,
    0x94, 0x41, 0x14, 0xc3, 0x91, 0x05, 0x11, 0x07, 0xe3, 0xcc, 0xc5, 0xfe, 0x93, 0x06, 0xf0, 0xff,
    0x14, 0xc1, 0x82, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
];

const WORD_WRITE: &[u8] = &[
    0x23, 0xa0, 0x05, 0x00, 0x13, 0x07, 0x45, 0x03, 0x0c, 0x43, 0x50, 0x43, 0x2e, 0x96, 0x21, 0x07,
    0x14, 0x43, 0x94, 0xc1, 0x91, 0x05, 0x11, 0x07, 0xe3, 0xcc, 0xc5, 0xfe, 0x93, 0x06, 0xf0, 0xff,
    0x14, 0xc1, 0x82, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
];

/// en: How long the host stays off the bus after starting a page erase or program (and does not
/// read the START stub's answer): the bootloader runs from flash, and a transfer while the
/// controller is busy now and then left a page that read back wrong (written again: 4 writes in 12
/// to a CH32V006 behind rv003usb's bootloader, 1 in 9 to a CH32V003 behind the UIAPduino's; none
/// in 16 and 18 with this wait, which costs about 1.5 s on 115 pages of 64 bytes). The fast page
/// operations take a few milliseconds.
/// ja: ページの消去・書き込みを始めた後に USB で話しかけない時間(START の返事も読まない)。bootloader
/// は flash から走り、controller が忙しい間の転送では、時々読み戻しの合わないページが出た。
const FLASH_BUSY_QUIET: Duration = Duration::from_millis(10);

/// en: `stubs/load64.S`: 64 bytes into the FLASH page buffer. The data comes XORed with a mask
/// ([`chunk_mask`]) and is XORed back on the part; each word's BUF_LOAD is followed by a read of
/// that flash address, which stalls until the load is done (rv003usb / minichlink's write_block;
/// polling FLASH_STATR.BSY instead never ended on a CH32V003 behind its bootloader). Assembled
/// with riscv-none-elf-gcc 14.3 (`-march=rv32ec_zicsr -mabi=ilp32e -nostartfiles -nostdlib
/// -Ttext 0x0 -mno-relax`, then objcopy -O binary).
/// ja: `stubs/load64.S`。64 byte を page buffer へ。中身は鍵で XOR して送り、石の上で戻す。word ごとの
/// BUF_LOAD の後にその番地を読み、終わるまで待たされる(BSY を読む待ちは V003 で終わらなかった)。
const LOAD64: &[u8] = &[
    0x13, 0x07, 0x05, 0x03, 0x0c, 0x43, 0x5c, 0x43, 0x10, 0x47, 0x54, 0x47, 0xb1, 0x8e, 0x94, 0xc1,
    0xb7, 0x06, 0x05, 0x00, 0xd4, 0xc3, 0x94, 0x41, 0x91, 0x05, 0x11, 0x07, 0x13, 0xf3, 0xf5, 0x03,
    0xe3, 0x15, 0x03, 0xfe, 0xfd, 0x56, 0x14, 0xc1, 0x82, 0x80, 0x01, 0x00,
];

/// en: The mask byte to XOR a chunk with on the wire: the one whose encoding needs the fewest USB
/// stuff bits (a bit stuffed after every six 1s in a row, bytes sent LSB first). rv003usb's
/// software USB refused a SET_REPORT full of 1-runs every time - 64 bytes of 0xFF or of 0x7F,
/// 0 of 6 each on a CH32V006 - while other content went through.
/// ja: 送るときに XOR する鍵(1 byte)。USB の bit stuffing(1 が 6 個続くたびに 1 bit)が最も少なく
/// なるもの。rv003usb のソフトの USB は、1 が長く続く報告(0xFF や 0x7F が 64 byte)を毎回拒んだ。
fn chunk_mask(chunk: &[u8]) -> u8 {
    let stuff_bits = |m: u8| {
        let (mut run, mut stuffed) = (0u32, 0u32);
        for &b in chunk {
            let x = b ^ m;
            for bit in 0..8 {
                if x >> bit & 1 == 1 {
                    run += 1;
                    if run == 6 {
                        stuffed += 1;
                        run = 0;
                    }
                } else {
                    run = 0;
                }
            }
        }
        stuffed
    };
    (0..=u8::MAX)
        .min_by_key(|&m| (stuff_bits(m), m))
        .unwrap_or(0)
}

/// en: `stubs/start.S`: FLASH_ADDR = the page, CTLR = PAGE_PG | STRT, and back at once - the host
/// waits for BSY. A stub that waited kept the bootloader from answering the GET_REPORT that
/// follows (EPIPE on 3 writes in 4 to a CH32V006).
/// ja: `stubs/start.S`。ページの番地を入れて STRT し、すぐ戻る(BSY は host が待つ。stub で待つと
/// 続く GET_REPORT に bootloader が答えられず EPIPE になった)。
const START: &[u8] = &[
    0x13, 0x07, 0x05, 0x02, 0x0c, 0x43, 0x5c, 0x43, 0x8c, 0xc7, 0xb7, 0x06, 0x01, 0x00, 0x93, 0x86,
    0x06, 0x04, 0xd4, 0xc3, 0xfd, 0x56, 0x14, 0xc1, 0x82, 0x80, 0x01, 0x00,
];

/// en: `stubs/crc32.S`: the CRC-32 (IEEE, zlib's) of each of a number of pages, written over its
/// args, one word a page (assembled as [`LOAD64`], with LLVM 21's clang / ld.lld / llvm-objcopy
/// from the ArduinoCore-CH32RV toolchain, `-Ttext 0 --image-base 0`; it gives LOAD64's bytes too).
/// ja: `stubs/crc32.S`。ページごとの CRC-32 を、引数の上に 1 ページ 1 word で書く。
const CRC32: &[u8] = &[
    0x41, 0x11, 0x22, 0xc0, 0x26, 0xc2, 0x06, 0xc4, 0x13, 0x07, 0x85, 0x06, 0x0c, 0x43, 0x50, 0x43,
    0x32, 0xc6, 0x14, 0x47, 0x37, 0x84, 0xb8, 0xed, 0x13, 0x04, 0x04, 0x32, 0xfd, 0x57, 0x32, 0x46,
    0x2e, 0x96, 0x03, 0xa3, 0x05, 0x00, 0xb3, 0xc7, 0x67, 0x00, 0x93, 0x04, 0x00, 0x02, 0x13, 0xf3,
    0x17, 0x00, 0x33, 0x03, 0x60, 0x40, 0x33, 0x73, 0x83, 0x00, 0x85, 0x83, 0xb3, 0xc7, 0x67, 0x00,
    0xfd, 0x14, 0xf5, 0xf4, 0x91, 0x05, 0xe3, 0x9e, 0xc5, 0xfc, 0x93, 0xc7, 0xf7, 0xff, 0x1c, 0xc3,
    0x11, 0x07, 0xfd, 0x16, 0xe1, 0xf6, 0x02, 0x44, 0x92, 0x44, 0x22, 0x43, 0x41, 0x01, 0xfd, 0x56,
    0x14, 0xc1, 0x02, 0x83,
];

/// The pages one [`CRC32`] exchange covers: its CRCs, from its args to the end of the report.
const CRC_PAGES: usize = (REPORT_SIZE - 4 - CRC32.len()) / 4;

/// en: CRC-32 (IEEE, reflected 0xEDB88320, as zlib's `crc32`), the one [`CRC32`] takes on the part.
/// ja: 石の上の [`CRC32`] と同じ CRC-32。
fn crc32(data: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & (crc & 1).wrapping_neg());
        }
    }
    !crc
}

const RUN_APP: &[u8] = &[
    0xb7, 0xf5, 0xff, 0x1f, 0x93, 0x87, 0xc5, 0x77, 0x03, 0xa7, 0x07, 0x00, 0x13, 0x57, 0x07, 0x01,
    0x83, 0x96, 0x07, 0x00, 0x93, 0xc7, 0xc6, 0x77, 0x63, 0x16, 0xf7, 0x00, 0x33, 0x87, 0xb6, 0x00,
    0x67, 0x00, 0x07, 0x00, 0xb7, 0x27, 0x02, 0x40, 0x93, 0x87, 0x87, 0x02, 0x37, 0x07, 0x67, 0x45,
    0x13, 0x07, 0x37, 0x12, 0x23, 0xa0, 0xe7, 0x00, 0xb7, 0x27, 0x02, 0x40, 0x93, 0x87, 0x87, 0x02,
    0x37, 0x97, 0xef, 0xcd, 0x13, 0x07, 0xb7, 0x9a, 0x23, 0xa0, 0xe7, 0x00, 0xb7, 0x27, 0x02, 0x40,
    0x93, 0x87, 0xc7, 0x00, 0x23, 0xa0, 0x07, 0x00, 0xb7, 0x27, 0x02, 0x40, 0x93, 0x87, 0x07, 0x01,
    0x13, 0x07, 0x00, 0x08, 0x23, 0xa0, 0xe7, 0x00, 0xb7, 0xf7, 0x00, 0xe0, 0x93, 0x87, 0x07, 0xd1,
    0x37, 0x07, 0x00, 0x80, 0x23, 0xa0, 0xe7, 0x00,
];

#[derive(Debug, Error)]
pub enum HidBootError {
    #[error("could not list the HID devices: {0}")]
    Init(String),
    /// The USB IDs looked for, as "1209:b803 or 1209:b003" (it named only the first before).
    #[error("no HID bootloader ({0}) was found")]
    NotFound(String),
    #[error("no HID bootloader at USB position {0}")]
    NotAt(String),
    #[error("{0} HID bootloaders are connected and this OS cannot tell them apart by position")]
    Ambiguous(usize),
    #[error("talking to the HID bootloader failed: {0}")]
    Transfer(String),
    #[error("the HID bootloader stopped answering (a command it was sent did not finish)")]
    Timeout,
    #[error("image is {actual} bytes; {part} code flash is {limit} bytes")]
    ImageTooLarge {
        actual: usize,
        limit: usize,
        part: String,
    },
    #[error(
        "the chip answered with id {0:#010x}, which belongs to no chip family ch32rv knows, so how it erases is not known (nothing written)"
    )]
    UnknownChip(u32),
    #[error("the chip's flash stayed locked after the unlock sequence (FLASH_CTLR={0:#010x})")]
    FlashLocked(u32),
    #[error(
        "the chip is read-protected, so the HID bootloader cannot write it (FLASH_OBR={0:#010x})"
    )]
    ReadProtected(u32),
    #[error("the chip reported a flash erase / write error (FLASH_STATR={0:#010x})")]
    FlashStatus(u32),
    #[error("verify failed: the page at {0:#010x} still differs from the image after three writes")]
    Verify(u32),
    #[error("internal error: a HID bootloader request was malformed (a bug in ch32rv)")]
    Payload,
}

#[derive(Debug, Clone)]
pub struct FlashReport {
    pub bytes: usize,
    /// Pages rewritten (erased and written), of [`Self::page_size`] bytes.
    pub sectors_written: usize,
    /// The erase page the write went by: 64 on a CH32V003, 256 on the CH32V00x.
    pub page_size: usize,
    /// Pages written again after a read-back that differed.
    pub rewritten: usize,
    /// The part the bootloader runs on, from its chip id (None when it did not resolve).
    pub part: Option<String>,
    pub vid: u16,
    pub pid: u16,
}

/// en: What the write goes by on the chip the bootloader runs on: the erase page (the fast page
/// erase, 64 B on a CH32V003 and 256 B on the CH32V00x) and the code flash size, from the chip id
/// it reads (0x1FFFF7C4 on a V003, 0x1FFFF704 on the others) through the device DB. An id of no
/// known family is an error; a chip that gives no id is taken as a CH32V003, as before.
/// ja: 書き込みの単位(消去のページ。V003 は 64 B、V00x は 256 B)と code flash の大きさ。chip id
/// から DB で引く。どの family でもない ID ならエラー。ID が読めなければ今までどおり V003 として扱う。
#[derive(Debug, Clone, PartialEq, Eq)]
struct Target {
    page: usize,
    flash: usize,
    part: Option<String>,
    /// The part, or its candidates ("CH32V006F8U6 / CH32V006F8U7"), for messages.
    name: Option<String>,
}

const V003_TARGET: Target = Target {
    page: SECTOR_SIZE,
    flash: V003_FLASH_SIZE,
    part: None,
    name: None,
};

/// en: The target for a chip id read from the part (see [`Target`]). A family-level match (the
/// part ambiguous) takes the family's page and the smallest flash of its candidates.
/// ja: chip id から引く。family までしか決まらなければ family のページと候補の最小の flash。
fn target_for_chip_id(id: u32) -> Option<Target> {
    let db = ch32rv_target::Db::builtin();
    let (family, flash, part, name) = match db.resolve_by_chip_id(id) {
        ch32rv_target::Resolution::Sku(s) => (
            s.family.clone(),
            s.flash_bytes,
            Some(s.sku.clone()),
            s.sku.clone(),
        ),
        // An id not in the DB: the family's page, the smallest flash of its series, no part named.
        ch32rv_target::Resolution::Family(f, cands) if cands.is_empty() => {
            let series = db.series_parts(id);
            let flash = series.iter().map(|c| c.flash_bytes).min()?;
            let name = format!("{f} family, chip id {id:#010x}");
            (f, flash, None, name)
        }
        ch32rv_target::Resolution::Family(f, cands) => {
            let flash = cands.iter().map(|c| c.flash_bytes).min()?;
            let name = cands
                .iter()
                .map(|c| c.sku.as_str())
                .collect::<Vec<_>>()
                .join(" / ");
            (f, flash, None, name)
        }
        ch32rv_target::Resolution::Unknown => return None,
    };
    let page = ch32rv_target::flash_geometry(&family)?.fast_erase as usize;
    (page >= SECTOR_SIZE && page.is_multiple_of(SECTOR_SIZE) && flash > 0).then_some(Target {
        page,
        flash: flash as usize,
        part,
        name: Some(name),
    })
}

/// The target for a part, series or family named by the user, of `family`.
fn target_for_name(db: &ch32rv_target::Db, family: &str, name: &str) -> Option<Target> {
    let flash = db
        .skus()
        .iter()
        .filter(|s| {
            [&s.sku, &s.series, &s.family]
                .iter()
                .any(|n| n.eq_ignore_ascii_case(name))
        })
        .map(|s| s.flash_bytes)
        .min()?;
    let page = ch32rv_target::flash_geometry(family)?.fast_erase as usize;
    (page >= SECTOR_SIZE && page.is_multiple_of(SECTOR_SIZE) && flash > 0).then_some(Target {
        page,
        flash: flash as usize,
        part: None,
        name: Some(name.to_owned()),
    })
}

/// en: Where the parts that carry this bootloader keep their id: a CH32V003 at 0x1FFFF7C4, the
/// CH32V00x and later at 0x1FFFF704 (0x1FFFF7C4 reads blank there).
/// ja: この bootloader の載る石が ID を置く番地。V003 は 0x1FFFF7C4、V00x 以降は 0x1FFFF704。
const CHIP_ID_ADDRS: [u32; 2] = [0x1FFF_F7C4, 0x1FFF_F704];

/// The USB IDs `ids` as "1209:b803 or 1209:b003", for messages.
fn id_list(ids: &[(u16, u16)]) -> String {
    ids.iter()
        .map(|(v, p)| format!("{v:04x}:{p:04x}"))
        .collect::<Vec<_>>()
        .join(" or ")
}

pub struct HidBoot {
    device: HidBackend,
    vid: u16,
    pid: u16,
    /// Whether this bootloader takes a report cut at its end marker ([`Report`]).
    short: std::cell::Cell<bool>,
    /// The chip id read through the bootloader, once ([`Self::read_chip`]).
    chip: std::cell::OnceCell<ChipRead>,
    /// What the user says the chip is, for one whose id says nothing ([`Self::assume_chip`]).
    assumed: std::cell::OnceCell<Target>,
}

/// What the chip id addresses held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChipRead {
    /// An id of a known part or family.
    Known(u32),
    /// Something that is an id of none.
    Other(u32),
    /// Blank, or not readable.
    Nothing,
}

/// en: The chip id at [`CHIP_ID_ADDRS`], read with `read` one after the other: the second is not
/// read when the first has the id of a listed part.
/// ja: `CHIP_ID_ADDRS` を順に読む。1 つ目が表にある型番の ID なら、2 つ目は読まない。
fn read_chip(mut read: impl FnMut(u32) -> Option<u32>) -> ChipRead {
    let mut other = None;
    let id = ch32rv_target::Db::builtin().chip_id_at(&CHIP_ID_ADDRS, |at| {
        let word = read(at).filter(|w| !matches!(w, 0 | 0xFFFF_FFFF | 0xE339_E339));
        other = other.or(word);
        word
    });
    match id.filter(|&id| target_for_chip_id(id).is_some()) {
        Some(id) => ChipRead::Known(id),
        None => other.map_or(ChipRead::Nothing, ChipRead::Other),
    }
}

enum HidBackend {
    Device(HidDevice),
    Replay,
}

impl HidBoot {
    pub fn open(usb_id: Option<(u16, u16)>) -> Result<Self, HidBootError> {
        Self::open_at(usb_id, None)
    }

    /// en: Open the bootloader at USB position `topology` (`<bus>-<ports>`, the `ch32rv-hid://` address
    /// discovery gives), or the first one found when `None`. Linux matches the position through
    /// the device's hidraw nodes; elsewhere HID paths carry no position, so the ID must be unique.
    /// ja: USB の位置 `topology`(discovery の `ch32rv-hid://` の値)の bootloader を開く。`None` なら最初の
    /// 1 台。Linux は hidraw ノードで位置を照合、他 OS は位置が取れないので ID が一意であること。
    pub fn open_at(
        usb_id: Option<(u16, u16)>,
        topology: Option<&str>,
    ) -> Result<Self, HidBootError> {
        let ids: &[(u16, u16)] = match usb_id.as_ref() {
            Some(id) => std::slice::from_ref(id),
            None => &DEFAULT_HID_IDS,
        };
        if ch32rv_usb::replay::active() {
            let recorded = ch32rv_usb::replay::device()
                .ok_or_else(|| HidBootError::Init("replay has no device".to_owned()))?;
            if ids.contains(&(recorded.vid, recorded.pid)) {
                let boot = Self {
                    device: HidBackend::Replay,
                    vid: recorded.vid,
                    pid: recorded.pid,
                    short: std::cell::Cell::new(true),
                    chip: std::cell::OnceCell::new(),
                    assumed: std::cell::OnceCell::new(),
                };
                if !boot.settle_report_length()? {
                    boot.commit(&payload(HALT_WAIT, &[], &[])?, false)?;
                }
                return Ok(boot);
            }
            return Err(HidBootError::NotFound(id_list(ids)));
        }

        #[cfg(target_os = "linux")]
        if let Some(t) = topology {
            return Self::open_linux_at(usb_id, t);
        }
        let api = hid_api().map_err(HidBootError::Init)?;
        // en: The interfaces at `topology`: the OS's own link from a HID interface to its USB
        // device (Linux sysfs, Windows devnode parents; `ch32rv_usb::device_of_hid`), any VID:PID,
        // as a bootloader known by its report descriptor may carry a development one. Where the
        // OS gives no such link (macOS) a candidate is taken, but only a unique one.
        // ja: 位置の HID の口(OS の対応で引く。VID:PID では絞らない)。対応の無い OS は一意のときだけ。
        let devs = match topology {
            Some(_) => ch32rv_usb::enumerate().map_err(|e| HidBootError::Init(e.to_string()))?,
            None => Vec::new(),
        };
        let mut unknown_position = false;
        let mut found = api
            .device_list()
            .filter(|d| match usb_id {
                Some(id) => (d.vendor_id(), d.product_id()) == id,
                None => {
                    ids.contains(&(d.vendor_id(), d.product_id()))
                        || is_bootloader_descriptor(d.usage_page(), d.usage(), d.path())
                }
            })
            .filter(|d| match topology {
                None => true,
                Some(t) => match ch32rv_usb::device_of_hid(&devs, &d.path().to_string_lossy()) {
                    Ok(u) => u.topology() == t,
                    Err(_) => {
                        unknown_position = true;
                        true
                    }
                },
            })
            .collect::<Vec<_>>()
            .into_iter();
        let first = found.next();
        if unknown_position {
            // A position was asked for but this OS cannot see it: only a unique one will do.
            let more = found.count();
            if more > 0 {
                return Err(HidBootError::Ambiguous(more + 1));
            }
        } else if let (Some(t), None) = (topology, &first) {
            return Err(HidBootError::NotAt(t.to_owned()));
        }
        if let Some(info) = first {
            let (vid, pid) = (info.vendor_id(), info.product_id());
            ch32rv_usb::capture::record_hid_device(
                vid,
                pid,
                info.serial_number(),
                &info.path().to_string_lossy(),
                info.product_string(),
            );
            let device = api
                .open_path(info.path())
                .map_err(|e| HidBootError::Transfer(e.to_string()))?;
            return Self::start(device, vid, pid);
        }
        Err(HidBootError::NotFound(id_list(ids)))
    }

    /// en: Linux, a position named: the HID interfaces of the device there, from its own sysfs
    /// ([`ch32rv_usb::hidraw`]). The bootloader is one with a known ID (or the one asked for), or
    /// with its report descriptor; anything else there, as the application still running, is not it
    /// (`NotAt`), and nothing more is listed: it is looked for many times over while awaited.
    /// ja: Linux で位置の指定があるとき、その device の sysfs だけを見る。既知の ID(指定があればその ID)
    /// か、記述子が bootloader のもの。ほかのもの(まだ走っているアプリなど)なら NotAt とし、全体は
    /// 列挙しない(待つ間に何度も見るため)。
    #[cfg(target_os = "linux")]
    fn open_linux_at(usb_id: Option<(u16, u16)>, topology: &str) -> Result<Self, HidBootError> {
        let (node, opened) = open_hid_at(topology, |n| match usb_id {
            Some(id) => (n.vid, n.pid) == id,
            None => DEFAULT_HID_IDS.contains(&(n.vid, n.pid)) || is_bootloader_node(n),
        })
        .ok_or_else(|| HidBootError::NotAt(topology.to_owned()))?;
        ch32rv_usb::capture::record_hid_device(
            node.vid,
            node.pid,
            node.serial.as_deref(),
            &node.path,
            node.product.as_deref(),
        );
        let device = opened.map_err(HidBootError::Transfer)?;
        Self::start(device, node.vid, node.pid)
    }

    /// The bootloader opened: told how long a report it takes, and halted waiting (HALT_WAIT).
    fn start(device: HidDevice, vid: u16, pid: u16) -> Result<Self, HidBootError> {
        let boot = Self {
            device: HidBackend::Device(device),
            vid,
            pid,
            short: std::cell::Cell::new(true),
            chip: std::cell::OnceCell::new(),
            assumed: std::cell::OnceCell::new(),
        };
        if !boot.settle_report_length()? {
            boot.commit(&payload(HALT_WAIT, &[], &[])?, false)?;
        }
        Ok(boot)
    }

    pub fn flash(&self, image: &[u8], run: bool) -> Result<FlashReport, HidBootError> {
        self.flash_with_progress(image, run, &mut |_, _| {})
    }

    /// en: Leave the bootloader for the application in flash, the request a write ends with. For
    /// a refusal before anything is written: rv003usb's bootloader stays while a host is there,
    /// so a board refused would otherwise wait in it until it is unplugged.
    /// ja: フラッシュ上のアプリを起動する(書き込みの最後と同じ要求)。何も書かずに止めたとき用。
    /// rv003usb のブートローダーはホストがいる間抜けないので、送らなければ抜き差しまで残る。
    pub fn run_app(&self) -> Result<(), HidBootError> {
        self.commit(&payload(RUN_APP, &[], &[])?, true).map(|_| ())
    }

    /// en: Whether an image of `len` bytes fits the code flash of the part the bootloader runs
    /// on ([`HidBootError::ImageTooLarge`] if not), before anything is written.
    /// ja: `len` byte の image が石のコードフラッシュに入るか(書く前に)。
    pub fn check_size(&self, len: usize) -> Result<(), HidBootError> {
        let target = self.target()?;
        if len > target.flash {
            return Err(HidBootError::ImageTooLarge {
                actual: len,
                limit: target.flash,
                part: target.name.unwrap_or_else(|| "CH32V003".to_owned()),
            });
        }
        Ok(())
    }

    /// The USB ID of the bootloader opened.
    pub fn usb_id(&self) -> (u16, u16) {
        (self.vid, self.pid)
    }

    /// en: [`Self::flash`], calling `progress(done, total)` in sectors after each one is checked
    /// (written or found already there) - a 14 KiB image is 229 sectors and a few seconds.
    /// ja: [`Self::flash`] と同じ。sector ごとに `progress(済んだ数, 全数)` を呼ぶ。
    pub fn flash_with_progress(
        &self,
        image: &[u8],
        run: bool,
        progress: &mut dyn FnMut(usize, usize),
    ) -> Result<FlashReport, HidBootError> {
        self.check_size(image.len())?;
        let target = self.target()?;
        let page = target.page;
        let padded_len = image.len().div_ceil(page) * page;
        let mut padded = vec![0xff; padded_len];
        padded[..image.len()].copy_from_slice(image);
        self.unlock_flash()?;

        // en: Page by page: the part's CRC-32 of each page ([`CRC32`], up to [`CRC_PAGES`] pages an
        // exchange) against the image's; a page that differs is erased once and written 64 bytes at
        // a time, then checked by its CRC again. Before, every page was read back whole, 64 bytes an
        // exchange, before and after (4 exchanges a 256-byte page, most of a rewrite's time). On a
        // CH32V00x the page erase takes 256 bytes; erasing before each 64-byte write (as for the
        // V003's 64-byte pages) took the quarters already written, and each was checked right after
        // its own write, so the write said "verified" with three quarters of every page left blank.
        // ja: ページごと。石の上で取ったページの CRC-32(1 回で CRC_PAGES ページまで)を image のものと
        // 比べ、違えば 1 回だけ消して 64 byte ずつ書き、もう一度 CRC で確かめる。以前は前後ともページ
        // 全体を 64 byte ずつ読み戻していた(256 byte のページで 4 往復。書き直しの時間の大半)。V00x の
        // ページ消去は 256 byte で、64 byte ごとに消していた(V003 の形)ために書いた分が消え、書いた
        // 直後の照合では一致したので、3/4 が空のまま verified と出ていた。
        let mut pages_written = 0;
        let mut rewritten = 0;
        // The quiet wait after each page erase / program, on every part (see FLASH_BUSY_QUIET).
        let quiet = FLASH_BUSY_QUIET;
        let total = padded_len / page;
        let mut crcs: Vec<u32> = Vec::new();
        for p in 0..total {
            let start = p * page;
            let expected = &padded[start..start + page];
            let want = crc32(expected);
            let addr = V003_FLASH_BASE + start as u32;
            if p % CRC_PAGES == 0 {
                crcs = self.page_crcs(addr, page, CRC_PAGES.min(total - p))?;
            }
            if crcs[p % CRC_PAGES] != want {
                // en: A page that checks wrong is erased and written again, twice at most (a
                // CH32V006 behind rv003usb's bootloader: 2 pages in 9 writes of 11 KB came back
                // wrong once, then right).
                // ja: 確かめて違うページは消して書き直す(2 回まで)。
                let mut ok = false;
                for attempt in 0..3 {
                    if attempt > 0 {
                        rewritten += 1;
                    }
                    self.erase_page(addr, quiet)?;
                    if expected.iter().any(|&b| b != 0xff) {
                        self.program_page(addr, expected, quiet)?;
                    }
                    if self.page_crcs(addr, page, 1)?[0] == want {
                        ok = true;
                        break;
                    }
                }
                if !ok {
                    return Err(HidBootError::Verify(addr));
                }
                pages_written += 1;
            }
            progress(p + 1, total);
        }
        let sectors_written = pages_written;
        if run {
            self.commit(&payload(RUN_APP, &[], &[])?, true)?;
        }
        Ok(FlashReport {
            bytes: image.len(),
            sectors_written,
            page_size: page,
            rewritten,
            part: target.part,
            vid: self.vid,
            pid: self.pid,
        })
    }

    fn unlock_flash(&self) -> Result<(), HidBootError> {
        let mut ctlr = self.read_word(FLASH_CTLR)?;
        if ctlr & 0x8080 != 0 {
            for (addr, value) in [
                (FLASH_KEYR, 0x4567_0123),
                (FLASH_KEYR, 0xcdef_89ab),
                (FLASH_OBKEYR, 0x4567_0123),
                (FLASH_OBKEYR, 0xcdef_89ab),
                (FLASH_MODEKEYR, 0x4567_0123),
                (FLASH_MODEKEYR, 0xcdef_89ab),
            ] {
                self.write_word(addr, value, false)?;
            }
            ctlr = self.read_word(FLASH_CTLR)?;
            if ctlr & 0x8080 != 0 {
                return Err(HidBootError::FlashLocked(ctlr));
            }
        }
        let obr = self.read_word(FLASH_OBR)?;
        if obr & 2 != 0 {
            return Err(HidBootError::ReadProtected(obr));
        }
        Ok(())
    }

    /// en: The part the bootloader runs on (see [`Target`]): by its id, else what
    /// [`Self::assume_chip`] was told; a V003 when it gives no id.
    /// ja: 石の ID から。無ければ `assume_chip` で言われたもの。ID が読めなければ V003。
    fn target(&self) -> Result<Target, HidBootError> {
        let read = self.read_chip();
        if let ChipRead::Known(id) = read
            && let Some(t) = target_for_chip_id(id)
        {
            return Ok(t);
        }
        match (self.assumed.get(), read) {
            (Some(t), _) => Ok(t.clone()),
            (None, ChipRead::Other(id)) => Err(HidBootError::UnknownChip(id)),
            (None, _) => Ok(V003_TARGET),
        }
    }

    /// en: What the user says the chip is (`--chip`: a part, a series or a family), used only when
    /// the chip's own id says nothing. A name the DB does not give one family for is ignored.
    /// ja: 利用者の言う型番・系列・family(`--chip`)。石の ID から分からないときだけ使う。
    pub fn assume_chip(&self, name: &str) {
        let db = ch32rv_target::Db::builtin();
        if let [family] = db.families_for_chip_name(name).as_slice()
            && let Some(t) = target_for_name(&db, family, name)
        {
            let _ = self.assumed.set(t);
        }
    }

    fn read_chip(&self) -> ChipRead {
        *self
            .chip
            .get_or_init(|| read_chip(|at| self.read_word(at).ok()))
    }

    /// en: The chip id of the part the bootloader runs on, read once through it ([`CHIP_ID_ADDRS`]).
    /// `None` when no address has the id of a known part or family.
    /// ja: bootloader の載る石の chip id(1 回だけ読む)。知っている型番か family の ID が無ければ None。
    pub fn chip_id(&self) -> Option<u32> {
        match self.read_chip() {
            ChipRead::Known(id) => Some(id),
            _ => None,
        }
    }

    /// en: The part's CRC-32 of `pages` (at most [`CRC_PAGES`]) pages of `len` bytes from `addr`.
    /// ja: `addr` からの `pages` ページ(`len` byte ずつ)の、石の上で取った CRC-32。
    fn page_crcs(&self, addr: u32, len: usize, pages: usize) -> Result<Vec<u32>, HidBootError> {
        let args = [addr, len as u32, pages as u32];
        let response = self.commit(&payload(CRC32, &args, &[])?, false)?;
        let at = 4 + CRC32.len();
        Ok((0..pages)
            .map(|k| {
                let o = at + 4 * k;
                u32::from_le_bytes([
                    response[o],
                    response[o + 1],
                    response[o + 2],
                    response[o + 3],
                ])
            })
            .collect())
    }

    /// Fast page erase of the page at `addr`.
    fn erase_page(&self, addr: u32, quiet: Duration) -> Result<(), HidBootError> {
        self.write_word(FLASH_CTLR, CTLR_PAGE_ER, false)?;
        self.write_word(FLASH_ADDR, addr, false)?;
        self.write_word(FLASH_CTLR, CTLR_PAGE_ER | CTLR_START, true)?;
        thread::sleep(quiet);
        self.wait_flash()
    }

    /// en: Program the (erased) page at `addr` with `data` (one page): as the EVT's
    /// FLASH_ROM_WRITE - reset the page buffer, load it a word at a time waiting for each
    /// BUF_LOAD to finish (64 bytes per report, [`LOAD64`]), then one STRT for the whole page
    /// ([`START`]). Before, a 64-byte stub started a program after each 64 bytes without waiting
    /// between the loads: on a CH32V006's 256-byte page that programmed each page in four parts,
    /// and now and then a page read back wrong (3 writes in 4 had one or two such pages).
    /// ja: 消したページに書く(EVT と同じ: buffer を空にし、word ごとに BUF_LOAD して BSY を待ち、
    /// ページ全体に STRT を 1 回)。以前は 64 byte ごとに STRT し、積む間も待たなかったので、V006 の
    /// 256 byte のページを 4 回に分けて書き、時々読み戻しが合わなかった。
    fn program_page(&self, addr: u32, data: &[u8], quiet: Duration) -> Result<(), HidBootError> {
        self.write_word(FLASH_CTLR, CTLR_PAGE_PG, false)?;
        self.write_word(FLASH_CTLR, CTLR_PAGE_PG | CTLR_BUF_RST, false)?;
        self.wait_flash()?;
        for (k, chunk) in data.chunks(SECTOR_SIZE).enumerate() {
            // en: An all-0xFF chunk is left out: the reset buffer already holds 0xFF there, and a
            // report of 64 0xFF bytes (the most USB bit stuffing there is) now and then did not
            // get through to rv003usb's software USB: the GET_REPORT after it came back EPIPE
            // (a CH32V006: 4 writes in 5 of a 10560-byte image, at its last page's padding).
            // ja: 全部 0xFF の塊は積まない(空にした buffer は既に 0xFF)。0xFF が 64 byte の報告
            // (USB の bit stuffing が最も多い)は、rv003usb のソフトの USB に時々届かず、続く
            // GET_REPORT が EPIPE になった。
            if chunk.iter().all(|&b| b == 0xff) {
                continue;
            }
            let at = addr + (k * SECTOR_SIZE) as u32;
            let m = chunk_mask(chunk);
            let wire: Vec<u8> = chunk.iter().map(|&b| b ^ m).collect();
            let mask = u32::from_le_bytes([m; 4]);
            self.commit(&payload(LOAD64, &[at, FLASH_STATR, mask], &wire)?, false)?;
        }
        self.commit(&payload(START, &[addr, FLASH_STATR], &[])?, true)?;
        thread::sleep(quiet);
        self.wait_flash()?;
        self.write_word(FLASH_CTLR, 0, false)
    }

    fn wait_flash(&self) -> Result<(), HidBootError> {
        for _ in 0..1000 {
            let status = self.read_word(FLASH_STATR)?;
            if status & 3 == 0 {
                return if status & 0x10 == 0 {
                    Ok(())
                } else {
                    Err(HidBootError::FlashStatus(status))
                };
            }
        }
        Err(HidBootError::Timeout)
    }

    fn read_word(&self, addr: u32) -> Result<u32, HidBootError> {
        let response = self.commit(&payload(WORD_READ, &[addr, 4], &[])?, false)?;
        let bytes: [u8; 4] = response[60..64]
            .try_into()
            .map_err(|_| HidBootError::Payload)?;
        Ok(u32::from_le_bytes(bytes))
    }

    fn write_word(&self, addr: u32, value: u32, long: bool) -> Result<(), HidBootError> {
        self.commit(
            &payload(WORD_WRITE, &[addr, 4], &value.to_le_bytes())?,
            long,
        )?;
        Ok(())
    }

    /// en: Whether this bootloader takes a report cut at its end marker, found by sending HALT_WAIT
    /// so (up to three times) and seeing it run; then HALT_WAIT has been done (`true`). rv003usb's
    /// own (1209:b003, 7f78d7b) does. The UIAPduino's (1209:b803) refused every cut report with
    /// EPROTO on Linux, and looks for the marker only in the last 4 bytes: Windows' hidapi pads a
    /// feature report to its full length, so there the SET goes through but nothing runs. It is
    /// sent whole 128-byte reports, as before. A random miss (about 1 in 7 on the bench's
    /// CH32V006) three times running is rare and only costs the speed.
    /// ja: 終わりの印で切った報告を受けるか。HALT_WAIT を切って 3 回まで送り、走ったかで決める(走れば
    /// HALT_WAIT は済み)。rv003usb のもの(b003)は受ける。UIAPduino のもの(b803)は Linux では毎回
    /// EPROTO で断り、印も最後の 4 byte しか見ない(Windows の hidapi は 128 byte に詰めて送るので、
    /// SET は通るが何も走らない)。そちらには今までどおり 128 byte で送る。
    fn settle_report_length(&self) -> Result<bool, HidBootError> {
        let report = payload(HALT_WAIT, &[], &[])?;
        for _ in 0..3 {
            if self
                .send_feature_report(&report.bytes[..report.len])
                .is_ok()
            {
                if self.answer(20)?.is_some() {
                    return Ok(true);
                }
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        self.short.set(false);
        Ok(false)
    }

    /// en: The bootloader's answer once the command has run (its first word -1), asked up to
    /// `tries` times; `None` if it never came.
    /// ja: 命令が走った後の答え(先頭の word が -1)。`tries` 回まで聞く。来なければ `None`。
    fn answer(&self, tries: usize) -> Result<Option<[u8; REPORT_SIZE]>, HidBootError> {
        let mut response = [0; REPORT_SIZE];
        for _ in 0..tries {
            response.fill(0);
            response[0] = REPORT_ID;
            match self.get_feature_report(&mut response) {
                Ok(n) if n > 1 && response[1] == 0xff => return Ok(Some(response)),
                Ok(_) => thread::sleep(Duration::from_millis(1)),
                Err(_) => thread::sleep(Duration::from_millis(5)),
            }
        }
        Ok(None)
    }

    fn commit(&self, report: &Report, no_reply: bool) -> Result<[u8; REPORT_SIZE], HidBootError> {
        let whole;
        let wire: &[u8] = if self.short.get() {
            &report.bytes[..report.len]
        } else {
            whole = report.whole();
            &whole
        };
        let mut last_error = None;
        for _ in 0..=10 {
            match self.send_feature_report(wire) {
                Ok(()) => {
                    last_error = None;
                    break;
                }
                Err(e) => {
                    last_error = Some(e.to_string());
                    thread::sleep(Duration::from_millis(2));
                }
            }
        }
        if let Some(error) = last_error {
            return Err(HidBootError::Transfer(error));
        }
        if no_reply {
            return Ok([0; REPORT_SIZE]);
        }

        self.answer(201)?.ok_or(HidBootError::Timeout)
    }

    fn send_feature_report(&self, report: &[u8]) -> Result<(), String> {
        match &self.device {
            HidBackend::Device(device) => {
                let result = device
                    .send_feature_report(report)
                    .map_err(|e| e.to_string());
                ch32rv_usb::capture::record_hid(false, report, result.is_ok());
                result
            }
            HidBackend::Replay => {
                if ch32rv_usb::replay::consume_hid_write(report) {
                    Ok(())
                } else {
                    Err("recorded HID feature-report write failed".to_owned())
                }
            }
        }
    }

    fn get_feature_report(&self, response: &mut [u8]) -> Result<usize, String> {
        match &self.device {
            HidBackend::Device(device) => match device.get_feature_report(response) {
                Ok(n) => {
                    ch32rv_usb::capture::record_hid(true, &response[..n], true);
                    Ok(n)
                }
                Err(e) => {
                    ch32rv_usb::capture::record_hid(true, &[], false);
                    Err(e.to_string())
                }
            },
            HidBackend::Replay => {
                let data = ch32rv_usb::replay::serve_hid_read()
                    .ok_or_else(|| "recorded HID feature-report read failed".to_owned())?;
                let n = data.len().min(response.len());
                response[..n].copy_from_slice(&data[..n]);
                Ok(n)
            }
        }
    }
}

/// en: A command report and how much of it goes on the wire: up to and including the end marker
/// (`0x1234abcd`), which the bootloader looks for in the last 4 bytes of each 8-byte packet and
/// runs the command on (rv003usb `usb_handle_user_data`), so the zeros after it need not be sent.
/// A short report is fewer packets for rv003usb's software USB to receive: on a CH32V006 behind
/// the bench's hubs about a quarter of the 128-byte SET_REPORTs came back EPIPE and were sent again
/// (Windows: 1 in 784). Windows' hidapi pads a feature report to its full length anyway; the marker
/// ends it there as before.
/// ja: 命令の報告と、そのうち送る長さ(終わりの印 `0x1234abcd` まで)。bootloader は 8 byte の
/// パケットごとに後ろ 4 byte の印を見て命令を走らせるので、その後の 0 は送らなくてよい。
struct Report {
    bytes: [u8; REPORT_SIZE],
    len: usize,
}

impl Report {
    /// en: The whole 128-byte report with the marker in its last 4 bytes, the one place the
    /// UIAPduino's bootloader (1209:b803) looks for it.
    /// ja: 128 byte 全体で、印を最後の 4 byte に(UIAPduino の bootloader はそこしか見ない)。
    fn whole(&self) -> [u8; REPORT_SIZE] {
        let mut b = self.bytes;
        if self.len < REPORT_SIZE {
            b[self.len - 4..self.len].fill(0);
            b[REPORT_SIZE - 4..].copy_from_slice(&0x1234_abcd_u32.to_le_bytes());
        }
        b
    }
}

impl std::ops::Index<std::ops::Range<usize>> for Report {
    type Output = [u8];
    fn index(&self, r: std::ops::Range<usize>) -> &[u8] {
        &self.bytes[r]
    }
}

impl std::ops::Index<usize> for Report {
    type Output = u8;
    fn index(&self, i: usize) -> &u8 {
        &self.bytes[i]
    }
}

fn payload(stub: &[u8], words: &[u32], data: &[u8]) -> Result<Report, HidBootError> {
    let used = 4 + stub.len() + words.len() * 4 + data.len();
    if used > REPORT_SIZE - 4 {
        return Err(HidBootError::Payload);
    }
    let mut report = [0; REPORT_SIZE];
    report[..4].copy_from_slice(&[REPORT_ID, 0, 0, 0]);
    let mut cursor = 4;
    report[cursor..cursor + stub.len()].copy_from_slice(stub);
    cursor += stub.len();
    for word in words {
        report[cursor..cursor + 4].copy_from_slice(&word.to_le_bytes());
        cursor += 4;
    }
    report[cursor..cursor + data.len()].copy_from_slice(data);
    // The marker in the second half of the first 8-byte packet that has room for it.
    let marker = (used + 3) / 8 * 8 + 4;
    report[marker..marker + 4].copy_from_slice(&0x1234_abcd_u32.to_le_bytes());
    Ok(Report {
        bytes: report,
        len: marker + 4,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use super::*;

    #[test]
    fn a_hid_listing_outlives_the_thread_that_asked_first() {
        // macOS: the first listing on a thread that ends, then more from others (SIGTRAP before).
        // A machine without a HID device answers an empty list; an error is an answer too.
        for _ in 0..3 {
            thread::spawn(|| listed_on_one_thread().map(|_| ()))
                .join()
                .expect("the asking thread")
                .ok();
            let _ = listed_on_one_thread();
        }
    }

    #[test]
    fn chunk_mask_breaks_up_the_one_runs() {
        // 64 bytes of 0xFF or 0x7F (refused by rv003usb's USB) go out with no stuff bits.
        for b in [0xffu8, 0x7f] {
            let m = chunk_mask(&[b; 64]);
            let wire: Vec<u8> = [b; 64].iter().map(|&x| x ^ m).collect();
            let mut run = 0;
            for x in &wire {
                for bit in 0..8 {
                    run = if x >> bit & 1 == 1 { run + 1 } else { 0 };
                    assert!(run < 6, "{b:#x} -> mask {m:#x}: six 1s in a row");
                }
            }
        }
        // Content that needs none keeps the mask 0.
        assert_eq!(chunk_mask(&[0u8; 64]), 0);
    }

    #[test]
    fn not_found_names_every_id_looked_for() {
        let e = HidBootError::NotFound(id_list(&DEFAULT_HID_IDS));
        assert_eq!(
            e.to_string(),
            "no HID bootloader (1209:b803 or 1209:b003) was found"
        );
    }

    #[test]
    fn target_by_chip_id() {
        // CH32V003F4P6: 64-byte pages, 16 KiB.
        let v003 = target_for_chip_id(0x0030_0500).expect("V003 resolves");
        assert_eq!((v003.page, v003.flash), (64, 16 * 1024));
        // CH32V006F8P7: 256-byte pages (the fast page erase), 62 KiB.
        let v006 = target_for_chip_id(0x0063_0600).expect("V006 resolves");
        assert_eq!((v006.page, v006.flash), (256, 62 * 1024));
        assert_eq!(v006.part.as_deref(), Some("CH32V006F8P7"));
        assert_eq!(target_for_chip_id(0x1234_5678), None);
        // A CH32M007 whose id is not in the DB (the K8U7's is not known): its family's pages, not
        // a V003's, and no part named.
        let m007 = target_for_chip_id(0x0077_0800).expect("the CH32V006 family");
        assert_eq!((m007.page, m007.flash, m007.part), (256, 62 * 1024, None));
        // A CH32V002 keeps the smallest of its own series.
        assert_eq!(
            target_for_chip_id(0x002f_0600)
                .expect("CH32V002 series")
                .flash,
            16 * 1024
        );
    }

    #[test]
    fn what_the_id_addresses_say() {
        use ChipRead::{Known, Nothing, Other};
        let read_chip =
            |w: [Option<u32>; 2]| super::read_chip(|at| w[usize::from(at == CHIP_ID_ADDRS[1])]);
        assert_eq!(read_chip([Some(0x0030_0510), None]), Known(0x0030_0510));
        assert_eq!(read_chip([Some(!0), Some(0x0077_0800)]), Known(0x0077_0800));
        // On a CH32V003 0x1FFFF704 is code of the bootloader; its own id counts first.
        assert_eq!(
            read_chip([Some(0x0030_0510), Some(0x1234_5678)]),
            Known(0x0030_0510)
        );
        assert_eq!(read_chip([Some(!0), Some(0x1234_5678)]), Other(0x1234_5678));
        // A V00x's id counts only where a V00x keeps it.
        assert_eq!(read_chip([Some(0x0063_0600), Some(0)]), Other(0x0063_0600));
        assert_eq!(read_chip([Some(!0), Some(0xE339_E339)]), Nothing);
        assert_eq!(read_chip([None, None]), Nothing);
    }

    #[test]
    fn a_named_chip_gives_its_pages() {
        let db = ch32rv_target::Db::builtin();
        let t = target_for_name(&db, "CH32V006", "CH32M007K8U7").expect("a part");
        assert_eq!((t.page, t.flash), (256, 62 * 1024));
        let t = target_for_name(&db, "CH32V003", "ch32v003").expect("a series");
        assert_eq!((t.page, t.flash), (64, 16 * 1024));
    }

    #[test]
    fn bootloader_descriptor_has_feature_aa() {
        // The UIAPduino softreboot bootloader's, read from sysfs (2026-12-02).
        let boot = [
            0x05, 0x01, 0x09, 0xff, 0xa1, 0x01, 0x75, 0x08, 0x95, 0x7f, 0x85, 0xaa, 0x09, 0xff,
            0xb1, 0x00, 0xc0,
        ];
        assert!(has_feature_id(&boot, 0xaa));
        assert!(!has_feature_id(&boot, 0xab));
        // The HID serial application's head: a feature report with no report ID.
        let app = [
            0x06, 0x32, 0xff, 0x09, 0x52, 0xa1, 0x01, 0x75, 0x08, 0x95, 0x40, 0x09, 0x01, 0xb1,
            0x02, 0xc0,
        ];
        assert!(!has_feature_id(&app, 0xaa));
    }

    #[test]
    fn load64_and_start_reports() {
        // The stubs read their args at a0 + 4 + their length (`addi a4, a0, ...`).
        let report = payload(
            LOAD64,
            &[V003_FLASH_BASE, FLASH_STATR, 0x0101_0101],
            &[0x5a; 64],
        )
        .expect("valid load64 payload");
        assert_eq!(report[0], 0xaa);
        assert_eq!(LOAD64[..4], [0x13, 0x07, 0x05, 0x03]); // addi a4, a0, 48
        assert_eq!(&report[48..52], &V003_FLASH_BASE.to_le_bytes());
        assert_eq!(&report[52..56], &FLASH_STATR.to_le_bytes());
        assert_eq!(&report[56..60], &[1; 4]);
        assert_eq!(&report[60..124], &[0x5a; 64]);
        assert_eq!(&report[124..128], &[0xcd, 0xab, 0x34, 0x12]);
        let start = payload(START, &[V003_FLASH_BASE, FLASH_STATR], &[]).expect("start payload");
        assert_eq!(START[..4], [0x13, 0x07, 0x05, 0x02]); // addi a4, a0, 32
        assert_eq!(&start[32..36], &V003_FLASH_BASE.to_le_bytes());
    }

    #[test]
    fn crc32_is_zlibs() {
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
        assert_eq!(crc32(&[0xff; 256]), 0xfea8_a821); // zlib.crc32(b"\xff" * 256)
        // The stub's args start right after it, and its CRCs fill the report from there.
        assert_eq!(4 + CRC32.len(), 104);
        assert_eq!(CRC_PAGES, 6);
    }

    #[test]
    fn report_ends_at_its_marker() {
        // The marker sits in the second half of the first 8-byte packet with room for it, and the
        // report goes on the wire up to it: a word read is 64 bytes, LOAD64 all 128.
        let read = payload(WORD_READ, &[FLASH_STATR, 4], &[]).expect("word read");
        assert_eq!(read.len, 64);
        assert_eq!(&read[60..64], &[0xcd, 0xab, 0x34, 0x12]);
        let write = payload(WORD_WRITE, &[FLASH_CTLR, 4], &[0; 4]).expect("word write");
        assert_eq!(write.len, 72);
        assert_eq!(&write[68..72], &[0xcd, 0xab, 0x34, 0x12]);
        let start = payload(START, &[V003_FLASH_BASE, FLASH_STATR], &[]).expect("start");
        assert_eq!(start.len, 48);
        let load = payload(LOAD64, &[V003_FLASH_BASE, FLASH_STATR, 0], &[0; 64]).expect("load64");
        assert_eq!(load.len, 128);
        let halt = payload(HALT_WAIT, &[], &[]).expect("halt");
        assert_eq!(
            (halt.len, &halt[20..24]),
            (24, &[0xcd, 0xab, 0x34, 0x12][..])
        );
    }

    #[test]
    fn rejects_oversized_payload() {
        assert!(matches!(
            payload(&[0; 121], &[], &[]),
            Err(HidBootError::Payload)
        ));
    }
}
