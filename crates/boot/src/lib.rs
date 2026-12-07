//! Clients for custom bootloaders.
//!
//! The first implemented route is the rv003usb/UIAPduino HID scratchpad
//! bootloader (`1209:b003`, UIAPduino `1209:b803`). The bootloader accepts a
//! 128-byte HID feature report containing a small RISC-V stub and executes it.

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
/// to a CH32V006 behind rv003usb's bootloader, none with this wait). The fast page operations take
/// a few milliseconds.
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
    #[error("HID initialization failed: {0}")]
    Init(String),
    #[error("HID bootloader {0:04x}:{1:04x} was not found")]
    NotFound(u16, u16),
    #[error("no HID bootloader at USB position {0}")]
    NotAt(String),
    #[error("{0} HID bootloaders are connected and this OS cannot tell them apart by position")]
    Ambiguous(usize),
    #[error("HID transfer failed: {0}")]
    Transfer(String),
    #[error("HID stub did not complete")]
    Timeout,
    #[error("image is {actual} bytes; CH32V003 code flash is {limit} bytes")]
    ImageTooLarge { actual: usize, limit: usize },
    #[error("flash is locked after the unlock sequence (CTLR={0:#010x})")]
    FlashLocked(u32),
    #[error("target is read-protected (OBR={0:#010x})")]
    ReadProtected(u32),
    #[error("flash operation failed (STATR={0:#010x})")]
    FlashStatus(u32),
    #[error("read-back mismatch at {0:#010x}")]
    Verify(u32),
    #[error("invalid HID scratchpad payload")]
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
/// it reads (0x1FFFF7C4 on a V003, 0x1FFFF704 on the others) through the device DB. A chip that
/// does not resolve is taken as a CH32V003, as before.
/// ja: 書き込みの単位(消去のページ。V003 は 64 B、V00x は 256 B)と code flash の大きさ。chip id
/// から DB で引く。引けなければ今までどおり V003 として扱う。
#[derive(Debug, Clone, PartialEq, Eq)]
struct Target {
    page: usize,
    flash: usize,
    part: Option<String>,
}

const V003_TARGET: Target = Target {
    page: SECTOR_SIZE,
    flash: V003_FLASH_SIZE,
    part: None,
};

/// en: The target for a chip id read from the part (see [`Target`]). A family-level match (the
/// part ambiguous) takes the family's page and the smallest flash of its candidates.
/// ja: chip id から引く。family までしか決まらなければ family のページと候補の最小の flash。
fn target_for_chip_id(id: u32) -> Option<Target> {
    let db = ch32rv_target::Db::builtin();
    let (family, flash, part) = match db.resolve_by_chip_id(id) {
        ch32rv_target::Resolution::Sku(s) => (s.family.clone(), s.flash_bytes, Some(s.sku.clone())),
        ch32rv_target::Resolution::Family(f, cands) => {
            let flash = cands.iter().map(|c| c.flash_bytes).min()?;
            (f, flash, None)
        }
        ch32rv_target::Resolution::Unknown => return None,
    };
    let page = ch32rv_target::flash_geometry(&family)?.fast_erase as usize;
    (page >= SECTOR_SIZE && page.is_multiple_of(SECTOR_SIZE) && flash > 0).then_some(Target {
        page,
        flash: flash as usize,
        part,
    })
}

pub struct HidBoot {
    device: HidBackend,
    vid: u16,
    pid: u16,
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
                };
                boot.commit(&payload(HALT_WAIT, &[], &[])?, false)?;
                return Ok(boot);
            }
            let (vid, pid) = usb_id.unwrap_or(DEFAULT_HID_IDS[0]);
            return Err(HidBootError::NotFound(vid, pid));
        }

        let api = HidApi::new().map_err(|e| HidBootError::Init(e.to_string()))?;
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
            let boot = Self {
                device: HidBackend::Device(device),
                vid,
                pid,
            };
            boot.commit(&payload(HALT_WAIT, &[], &[])?, false)?;
            return Ok(boot);
        }
        let (vid, pid) = usb_id.unwrap_or(DEFAULT_HID_IDS[0]);
        Err(HidBootError::NotFound(vid, pid))
    }

    pub fn flash(&self, image: &[u8], run: bool) -> Result<FlashReport, HidBootError> {
        self.flash_with_progress(image, run, &mut |_, _| {})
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
        let target = self.target();
        if image.len() > target.flash {
            return Err(HidBootError::ImageTooLarge {
                actual: image.len(),
                limit: target.flash,
            });
        }
        let page = target.page;
        let padded_len = image.len().div_ceil(page) * page;
        let mut padded = vec![0xff; padded_len];
        padded[..image.len()].copy_from_slice(image);
        self.unlock_flash()?;

        // en: Page by page: a page that differs is erased once and written 64 bytes at a time,
        // then read back whole. On a CH32V00x the page erase takes 256 bytes; erasing before each
        // 64-byte write (as for the V003's 64-byte pages) took the quarters already written, and
        // each was checked right after its own write, so the write said "verified" with three
        // quarters of every page left blank.
        // ja: ページごと。違えば 1 回だけ消し、64 byte ずつ書いてからページ全体を読み戻す。V00x の
        // ページ消去は 256 byte で、64 byte ごとに消していた(V003 の形)ために書いた分が消え、書いた
        // 直後の照合では一致したので、3/4 が空のまま verified と出ていた。
        let mut pages_written = 0;
        let mut rewritten = 0;
        // en: The quiet wait after a page erase / program, on the parts with pages larger than
        // 64 bytes (the CH32V00x): a CH32V003 never needed it, and its 64-byte pages would take
        // it some 200 times for a 7 KB image (12 s against 3 s).
        // ja: 消去・書き込みの後の待ちは 64 byte より大きいページの石(V00x)だけ。V003 は要らず、
        // 64 byte のページで 7 KB なら 200 回ほど待つことになる(3 秒が 12 秒に)。
        let quiet = if page > SECTOR_SIZE {
            FLASH_BUSY_QUIET
        } else {
            Duration::ZERO
        };
        let total = padded_len / page;
        for p in 0..total {
            let start = p * page;
            let expected = &padded[start..start + page];
            let addr = V003_FLASH_BASE + start as u32;
            if self.read_page(addr, page)? != expected {
                // en: A page that reads back wrong is erased and written again, twice at most
                // (a CH32V006 behind rv003usb's bootloader: 2 pages in 9 writes of 11 KB came back
                // wrong once, then right).
                // ja: 読み戻しが違うページは消して書き直す(2 回まで)。
                let mut ok = false;
                for attempt in 0..3 {
                    if attempt > 0 {
                        rewritten += 1;
                    }
                    self.erase_page(addr, quiet)?;
                    if expected.iter().any(|&b| b != 0xff) {
                        self.program_page(addr, expected, quiet)?;
                    }
                    if self.read_page(addr, page)? == expected {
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

    /// The part the bootloader runs on (see [`Target`]); a V003 when it does not resolve.
    fn target(&self) -> Target {
        // V003: 0x1FFFF7C4; the CH32V00x and later: 0x1FFFF704 (0x1FFFF7C4 reads blank there).
        for at in [0x1FFF_F7C4, 0x1FFF_F704] {
            if let Ok(id) = self.read_word(at)
                && id != 0
                && id != 0xFFFF_FFFF
                && id != 0xE339_E339
                && let Some(t) = target_for_chip_id(id)
            {
                return t;
            }
        }
        V003_TARGET
    }

    /// Read `len` bytes (a multiple of 64) at `addr`.
    fn read_page(&self, addr: u32, len: usize) -> Result<Vec<u8>, HidBootError> {
        let mut out = Vec::with_capacity(len);
        for k in 0..len / SECTOR_SIZE {
            out.extend(self.read64(addr + (k * SECTOR_SIZE) as u32)?);
        }
        Ok(out)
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

    fn read64(&self, addr: u32) -> Result<Vec<u8>, HidBootError> {
        let response = self.commit(&payload(WORD_READ, &[addr, 64], &[])?, false)?;
        Ok(response[60..124].to_vec())
    }

    fn commit(
        &self,
        report: &[u8; REPORT_SIZE],
        no_reply: bool,
    ) -> Result<[u8; REPORT_SIZE], HidBootError> {
        let mut last_error = None;
        for _ in 0..=10 {
            match self.send_feature_report(report) {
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

        let mut response = [0; REPORT_SIZE];
        for _ in 0..=200 {
            response.fill(0);
            response[0] = REPORT_ID;
            match self.get_feature_report(&mut response) {
                Ok(n) if n > 1 && response[1] == 0xff => return Ok(response),
                Ok(_) => thread::sleep(Duration::from_millis(1)),
                Err(_) => thread::sleep(Duration::from_millis(5)),
            }
        }
        Err(HidBootError::Timeout)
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

fn payload(stub: &[u8], words: &[u32], data: &[u8]) -> Result<[u8; REPORT_SIZE], HidBootError> {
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
    report[REPORT_SIZE - 4..].copy_from_slice(&0x1234_abcd_u32.to_le_bytes());
    Ok(report)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use super::*;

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
    fn target_by_chip_id() {
        // CH32V003F4P6: 64-byte pages, 16 KiB.
        let v003 = target_for_chip_id(0x0030_0500).expect("V003 resolves");
        assert_eq!((v003.page, v003.flash), (64, 16 * 1024));
        // CH32V006F8P7: 256-byte pages (the fast page erase), 62 KiB.
        let v006 = target_for_chip_id(0x0063_0600).expect("V006 resolves");
        assert_eq!((v006.page, v006.flash), (256, 62 * 1024));
        assert_eq!(v006.part.as_deref(), Some("CH32V006F8P7"));
        assert_eq!(target_for_chip_id(0x1234_5678), None);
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
    fn rejects_oversized_payload() {
        assert!(matches!(
            payload(&[0; 121], &[], &[]),
            Err(HidBootError::Payload)
        ));
    }
}
