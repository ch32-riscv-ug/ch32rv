//! en: WCH-Link probe session over the command endpoint pair (OUT 0x01 / IN 0x81). Byte layouts
//! follow wch-protocols `protocols/pc-to-link.ja.md#commands`, whose table source is
//! `protocols/data/wchlink-commands.csv`; every request frame is built by [`Request`], and a unit
//! test checks those frames against the CSV.
//!
//! ja: WCH-Link の probe セッション(command endpoint OUT 0x01 / IN 0x81)。byte 配列は wch-protocols
//! `protocols/pc-to-link.ja.md#commands`(表の正本は `protocols/data/wchlink-commands.csv`)に従う。
//! request frame はすべて [`Request`] が作り、その frame を CSV と突き合わせる unit test がある。

use std::time::Duration;

use ch32rv_dmi::{DmiError, DtmAccess};
use ch32rv_usb::{UsbDeviceInfo, UsbError, UsbInterface};
use thiserror::Error;

use crate::{PID_LINK_RISCV, VID_WCH};

const EP_OUT: u8 = 0x01;
const EP_IN: u8 = 0x81;
const CMD_CONTROL: u8 = 0x0d;
const CMD_SET_SPEED: u8 = 0x0c;
const CMD_DMI_OP: u8 = 0x08;
const CMD_SET_MEM_REGION: u8 = 0x01;
const CMD_SET_READ_MEM_REGION: u8 = 0x03;
const CMD_PROGRAM: u8 = 0x02;
const CMD_CONFIG_CHIP: u8 = 0x06;
const CMD_RESET: u8 = 0x0b;
const CMD_IAP: u8 = 0x0f;
const CMD_CHIP_INFO: u8 = 0x11;
const CMD_MODE: u8 = 0xff;
const DATA_EP_OUT: u8 = 0x02;
const DATA_EP_IN: u8 = 0x82;
const DEFAULT_TIMEOUT: Duration = Duration::from_millis(500);

/// en: Largest packet a full-speed bulk endpoint can deliver. A bulk IN request is rounded up to
/// the endpoint's packet size, so a read buffer smaller than this means "asked for a whole packet,
/// then failed because a whole packet arrived" - read into this and slice out what the protocol
/// defines. ja: full-speed bulk endpoint の最大 packet。bulk IN の要求は packet サイズへ切り上げ
/// られるので、これより小さい buffer は「packet 丸ごと要求して、丸ごと来たら失敗」を意味する。
/// これで受けてプロトコル上の必要分だけ切り出す。
const MAX_BULK_PACKET: usize = 64;

/// en: One command-endpoint frame: `0x81 cmd len payload` (wch-protocols
/// `protocols/pc-to-link.ja.md#frame`). `len` is the payload length; the caller keeps it within
/// one 64-byte packet. ja: command EP の frame `0x81 cmd len payload` を 1 つ作る。
pub fn frame(cmd: u8, payload: &[u8]) -> Vec<u8> {
    let mut tx = Vec::with_capacity(payload.len() + 3);
    tx.push(0x81);
    tx.push(cmd);
    tx.push(payload.len() as u8);
    tx.extend_from_slice(payload);
    tx
}

/// en: The request a [`WchLink`] method sends, as `cmd` + payload. Each constructor is the one
/// place that method's bytes are written, so [`Request::frame`] gives exactly what goes on the
/// command endpoint - the frames a test compares with wch-protocols'
/// `protocols/data/wchlink-commands.csv` (constructor names follow the CSV `id`s, `cmd-*`).
/// ja: [`WchLink`] の各メソッドが送る要求(`cmd` + payload)。メソッドの byte はここにしか書かないので、
/// [`Request::frame`] が command EP に出る byte そのものになる(test が wch-protocols の CSV と比べる)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub cmd: u8,
    pub payload: Vec<u8>,
}

impl Request {
    fn new(cmd: u8, payload: &[u8]) -> Self {
        Self {
            cmd,
            payload: payload.to_vec(),
        }
    }

    /// The whole frame on the wire (`0x81 cmd len payload`).
    pub fn frame(&self) -> Vec<u8> {
        frame(self.cmd, &self.payload)
    }

    /// GetProbeInfo (`cmd-get-probe-info`).
    pub fn probe_info() -> Self {
        Self::new(CMD_CONTROL, &[0x01])
    }

    /// AttachChip (`cmd-attach-chip`).
    pub fn attach_chip() -> Self {
        Self::new(CMD_CONTROL, &[0x02])
    }

    /// RedetectChip (`cmd-redetect-chip`).
    pub fn redetect_chip() -> Self {
        Self::new(CMD_CONTROL, &[0x03])
    }

    /// DetachChip (`cmd-detach-chip`).
    pub fn detach_chip() -> Self {
        Self::new(CMD_CONTROL, &[0xff])
    }

    /// SetSpeed (`cmd-set-speed`).
    pub fn set_speed(family_byte: u8, speed: Speed) -> Self {
        Self::new(CMD_SET_SPEED, &[family_byte, speed as u8])
    }

    /// DmiOp (`cmd-dmi-op`): `addr data_be32 op`.
    pub fn dmi_op(addr: u8, data: u32, op: u8) -> Self {
        let mut payload = [0u8; 6];
        payload[0] = addr;
        payload[1..5].copy_from_slice(&data.to_be_bytes());
        payload[5] = op;
        Self::new(CMD_DMI_OP, &payload)
    }

    /// CheckReadProtect (`cmd-check-read-protect`).
    pub fn check_read_protect() -> Self {
        Self::new(CMD_CONFIG_CHIP, &[0x01])
    }

    /// Unprotect (`cmd-unprotect`).
    pub fn unprotect() -> Self {
        Self::new(CMD_CONFIG_CHIP, &[0x02])
    }

    /// EraseFlash, whole chip (`cmd-erase-flash`).
    pub fn erase_flash() -> Self {
        Self::new(CMD_PROGRAM, &[0x01])
    }

    /// SetWriteMemoryRegion (`cmd-set-write-memory-region`): `addr_be32 len_be32`.
    pub fn set_write_memory_region(addr: u32, len: u32) -> Self {
        Self::new(CMD_SET_MEM_REGION, &region(addr, len))
    }

    /// WriteFlashOP, followed by the stub on the data endpoint (`cmd-write-flash-op`).
    pub fn write_flash_op() -> Self {
        Self::new(CMD_PROGRAM, &[0x05])
    }

    /// Confirm (`cmd-write-flash-confirm`); the reply echoes `0x07`.
    pub fn write_flash_confirm() -> Self {
        Self::new(CMD_PROGRAM, &[0x07])
    }

    /// WriteFlash, followed by the data chunks (`cmd-write-flash`).
    pub fn write_flash() -> Self {
        Self::new(CMD_PROGRAM, &[0x02])
    }

    /// End of the stub write (`cmd-write-flash-end`).
    pub fn write_flash_end() -> Self {
        Self::new(CMD_PROGRAM, &[0x08])
    }

    /// SetReadMemoryRegion (`cmd-set-read-memory-region`): `addr_be32 len_be32`.
    pub fn set_read_memory_region(addr: u32, len: u32) -> Self {
        Self::new(CMD_SET_READ_MEM_REGION, &region(addr, len))
    }

    /// ReadMemory, followed by the data-endpoint stream (`cmd-read-memory`).
    pub fn read_memory() -> Self {
        Self::new(CMD_PROGRAM, &[0x0c])
    }

    /// SetPower (`cmd-set-power-3v3` / `cmd-set-power-5v`): 3.3V on `09` / off `0a`, 5V on `0b` /
    /// off `0c`.
    pub fn set_power(rail_5v: bool, on: bool) -> Self {
        let sub = match (rail_5v, on) {
            (false, true) => 0x09,
            (false, false) => 0x0a,
            (true, true) => 0x0b,
            (true, false) => 0x0c,
        };
        Self::new(CMD_CONTROL, &[sub])
    }

    /// Mode switch RISC-V -> DAP (`cmd-mode-to-dap`), to the RISC-V-mode command endpoint.
    pub fn mode_to_dap() -> Self {
        Self::new(CMD_MODE, &[0x41])
    }

    /// Mode switch DAP -> RISC-V (`cmd-mode-to-riscv`), to the DAP device's OUT endpoint 0x02.
    pub fn mode_to_riscv() -> Self {
        Self::new(CMD_MODE, &[0x52])
    }

    /// IAP entry (`cmd-iap-entry`).
    pub fn iap_entry() -> Self {
        Self::new(CMD_IAP, &[0x01])
    }

    /// Soft reset, Reset sub `0x01` (`cmd-soft-reset`).
    pub fn soft_reset() -> Self {
        Self::new(CMD_RESET, &[0x01])
    }

    /// EraseCodeFlash by power off (`cmd-erase-code-flash-power-off`).
    pub fn erase_code_flash_by_power_off(family_byte: u8) -> Self {
        Self::new(CMD_CONTROL, &[0x0f, family_byte])
    }

    /// EraseCodeFlash by RST pin (`cmd-erase-code-flash-rst`).
    pub fn erase_code_flash_by_rst(family_byte: u8) -> Self {
        Self::new(CMD_CONTROL, &[0x08, family_byte])
    }

    /// SDI print enable `ee 00` / disable `ee 01` (`cmd-sdi-print-enable` / `-disable`).
    pub fn sdi_print(enable: bool) -> Self {
        Self::new(CMD_CONTROL, &[0xee, if enable { 0x00 } else { 0x01 }])
    }

    /// RstOut on `13` / off `14` (`cmd-rst-out`).
    pub fn rst_out(asserted: bool) -> Self {
        Self::new(CMD_CONTROL, &[if asserted { 0x13 } else { 0x14 }])
    }

    /// ChipInfo (`cmd-chip-info`); the reply is a raw 20-byte block, not a frame.
    pub fn chip_info() -> Self {
        Self::new(CMD_CHIP_INFO, &[0x05])
    }
}

/// `addr_be32 len_be32`, the payload of both memory-region commands.
fn region(addr: u32, len: u32) -> [u8; 8] {
    let mut r = [0u8; 8];
    r[..4].copy_from_slice(&addr.to_be_bytes());
    r[4..].copy_from_slice(&len.to_be_bytes());
    r
}

/// en: Flash parameters that vary by chip family (wch-protocols protocols/pc-to-link.ja.md#flash, from wlink).
/// ja: chip family ごとに変わる flash パラメータ(wlink 由来)。
#[derive(Debug, Clone, Copy)]
pub struct FlashParams {
    /// Flash loader stub run in target RAM.
    pub stub: &'static [u8],
    /// Data-endpoint packet size (the stub and each chunk are padded to this).
    pub data_packet_size: usize,
    /// fastprogram chunk size.
    pub write_pack_size: usize,
    /// Whether this family accepts the flash-protection command group.
    pub supports_protect: bool,
    /// Whether this family accepts power-off / RST special erase.
    pub supports_special_erase: bool,
}

/// en: DMI operation status from the probe (byte 5 of the DmiOp reply).
/// ja: DmiOp 応答の byte 5 が返す DMI 操作の状態。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DmiStatus {
    Success,
    Failed,
    Busy,
    Other(u8),
}

impl DmiStatus {
    fn from_u8(v: u8) -> Self {
        match v {
            0 => DmiStatus::Success,
            2 => DmiStatus::Failed,
            3 => DmiStatus::Busy,
            other => DmiStatus::Other(other),
        }
    }
}

/// One DmiOp reply: `[addr, data_be32, op]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DmiReply {
    pub addr: u8,
    pub data: u32,
    pub status: DmiStatus,
}

/// en: Debug speed. WCH-Link supports exactly three steps; the wire encoding is inverted
/// (High=0x01 ... Low=0x03). The per-variant figures are the nominal ones; on a WCH-LinkE
/// fw 2.22 + CH32L103 the measured SWCLK is ~0.47 / ~0.89 / ~0.89 MHz, with High reaching
/// ~2.5 MHz (~10 MHz on a CH32V203) only on the flash program path (wch-protocols protocols/link-to-target.ja.md#speed).
/// ja: debug 速度。WCH-Link は 3 段階のみで、wire 上の符号は逆順(High=0x01 ... Low=0x03)。
/// 各 variant の値は公称。LinkE fw 2.22 + L103 の実測は約 0.47 / 0.89 / 0.89 MHz で、High が
/// 速くなるのは flash の Program 経路だけ(L103 約 2.5 MHz、V203 約 10 MHz。wch-protocols
/// protocols/link-to-target.ja.md#speed)。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum Speed {
    /// 400 kHz nominal
    Low = 0x03,
    /// 4 MHz nominal
    Medium = 0x02,
    /// 6 MHz nominal
    #[default]
    High = 0x01,
}

/// en: Family byte reported by AttachChip (wch-protocols protocols/pc-to-link.ja.md#chip-identification, attested from
/// probe-rs). Returns None for unknown values — including, until measured, the 7 gap series.
/// ja: AttachChip が返す family byte の名前(attested)。未知値(gap 7 series を含む)は None。
pub fn family_name(byte: u8) -> Option<&'static str> {
    Some(match byte {
        0x01 => "CH32V103",
        0x02 => "CH57x",
        0x03 => "CH56x",
        0x04 => "CH32F10x",
        0x05 => "CH32V20x",
        0x06 => "CH32V30x",
        0x07 => "CH58x",
        0x09 => "CH32V003",
        0x0A => "CH8571",
        0x0B => "CH59x",
        0x0C => "CH643",
        0x0D => "CH32X035",
        0x0E => "CH32L103",
        0x49 => "CH641",
        0x4E => "CH32V00X",
        0x86 => "CH32V317",
        // WCH-LinkE 2.22 + CH32M030, measured 2026-10-10.
        0x8E => "CH32M030",
        0x8B => "CH570/572",
        // WCH-LinkE 2.22 + CH32V407, measured 2026-10-10 (target-info-v407 capture).
        0xA6 => "CH32V407",
        0xC6 => "CH32H4",
        // WCH-LinkE 2.22 + CH32V205RCT6, measured 2026-10-08 (target.info capture).
        0xCE => "CH32V205",
        // WCH-LinkE 2.22 + CH32X315MCU6, measured 2026-10-08.
        0xE6 => "CH32X315",
        _ => return None,
    })
}

/// AttachChip result: family byte and the 32-bit chip id (big-endian on the wire).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttachInfo {
    pub family_byte: u8,
    pub chip_id: u32,
}

/// en: ChipInfo (`0x81 0x11 0x01 0x05`) result. The reply is a raw 20-byte block with no
/// frame header: `flash_kib(be16 at [2:4]) | uuid[4:12] | protection[12:16] | chip_id[16:20]`
/// (the KiB value is widened to bytes in `flash_bytes`).
/// Source: board-identify `wch_link.py` (measured) + wlink.
/// ja: ChipInfo の結果。応答はフレームヘッダ無しの生 20 byte。出典は board-identify(実測)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChipInfo {
    /// Flash size in bytes (the probe reports KiB; converted at the boundary for a uniform unit).
    pub flash_bytes: u32,
    pub uuid: [u8; 8],
    /// Interpretation not yet established; exposed raw (wch-protocols protocols/pc-to-link.ja.md#chip-identification).
    pub protection_raw: [u8; 4],
    pub chip_id_echo: u32,
}

/// en: ChipInfo outcomes that are data, not transport errors.
/// ja: transport エラーではない ChipInfo の結果分類。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChipInfoStatus {
    Ok(ChipInfo),
    /// UUID is all-zero / all-ff: the part did not answer or refused.
    NoAnswer,
    /// en: The whole reply is one repeating 32-bit word: the probe (LinkE) holds a corrupted
    /// readback of its target. Persists across attach cycles and target power cycles;
    /// recovery is RedetectChip + detach + re-attach (board-identify, measured).
    /// ja: 応答全体が同一 32bit word の繰り返し。probe(LinkE)側が壊れた読み値を保持する
    /// 既知バグ。attach し直しや target の電源断では直らず、RedetectChip+detach+再attach で
    /// 復旧する(board-identify 実測)。
    CorruptedReadback,
}

#[derive(Debug, Error)]
#[non_exhaustive]
pub enum WchLinkError {
    #[error(transparent)]
    Usb(#[from] UsbError),
    #[error("not a WCH-Link in RISC-V mode ({0})")]
    NotRiscvMode(String),
    #[error(
        "the probe reported that it could not carry out the request (WCH-Link reply {})",
        hex_bytes(raw)
    )]
    Protocol { reason: u8, raw: Vec<u8> },
    #[error("the probe sent a reply ch32rv did not expect (WCH-Link reply {})", hex_bytes(.0))]
    UnexpectedResponse(Vec<u8>),
    #[error("the probe took only {written} of the {expected} bytes sent to it over USB")]
    ShortWrite { written: usize, expected: usize },
    #[error(
        "internal error: a {0}-byte command payload is longer than a WCH-Link command can carry"
    )]
    PayloadTooLong(usize),
    /// The probe answered a command it does not implement (`0xff`).
    #[error("the probe does not support {0}")]
    Unsupported(&'static str),
    /// A Debug Module operation through the probe failed (the CH32M030's reset).
    #[error("resetting the target through its debug module failed: {0}")]
    Dmi(String),
}

/// en: `81 55 01 02` style, for messages (an empty reply reads "none").
/// ja: メッセージ用の 16 進表記(空なら "none")。
fn hex_bytes(b: &[u8]) -> String {
    if b.is_empty() {
        return "none".to_owned();
    }
    b.iter()
        .map(|x| format!("{x:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// WCH-Link hardware variant, reported by GetProbeInfo (byte 2 of the payload).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Variant {
    /// WCH-Link (CH549). No 1-wire SWIO support.
    Ch549,
    /// WCH-LinkE (CH32V305). The full-featured probe.
    LinkE,
    /// WCH-LinkS (CH32V203).
    LinkS,
    /// WCH-DAPLink (value 4; ch32-device-data read_link_version.py / MRS extension.js).
    DapLink,
    /// WCH-LinkW (CH32V208, wireless).
    LinkW,
    /// en: Unknown variant byte: reported as-is instead of failing, so listing keeps working
    /// on new hardware (the CLI attaches a warning).
    /// ja: 未知の variant byte。失敗にせずそのまま報告する(CLI が警告を付ける)。
    Unknown(u8),
}

impl Variant {
    /// en: Values 1 / 2 (0x12) / 3 / 5 (0x85) per probe-rs and wlink (attested).
    /// ja: 値は probe-rs / wlink による 1 / 2(0x12) / 3 / 5(0x85)(attested)。
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Variant::Ch549,
            2 | 0x12 => Variant::LinkE,
            3 => Variant::LinkS,
            4 => Variant::DapLink,
            5 | 0x85 => Variant::LinkW,
            other => Variant::Unknown(other),
        }
    }

    /// en: The stable ID a caller compares (JSON `probe.variant`, docs/freeze-decisions.ja.md §7);
    /// [`Self::name`] is only for people.
    /// ja: 照合に使う安定した ID(JSON の `probe.variant`)。[`Self::name`] は人向けの表示だけ。
    pub fn id(&self) -> String {
        match self {
            Variant::Ch549 => "link-ch549".to_owned(),
            Variant::LinkE => "linke".to_owned(),
            Variant::LinkS => "links".to_owned(),
            Variant::DapLink => "daplink".to_owned(),
            Variant::LinkW => "linkw".to_owned(),
            Variant::Unknown(v) => format!("unknown-{v:02x}"),
        }
    }

    pub fn name(&self) -> String {
        match self {
            Variant::Ch549 => "WCH-Link(CH549)".to_owned(),
            Variant::LinkE => "WCH-LinkE".to_owned(),
            Variant::LinkS => "WCH-LinkS".to_owned(),
            Variant::DapLink => "WCH-DAPLink".to_owned(),
            Variant::LinkW => "WCH-LinkW".to_owned(),
            Variant::Unknown(v) => format!("WCH-Link(unknown variant {v:#04x})"),
        }
    }
}

/// en: Firmware mode from GetProbeInfo payload byte 3 (0=RISC-V, 1=ARM). Only the CH549
/// Link ships separate RV/ARM firmware; source: ch32-device-data read_link_version.py.
/// ja: GetProbeInfo payload 4 byte 目の firmware mode(0=RISC-V, 1=ARM)。RV/ARM で
/// 別 firmware を持つのは CH549 のみ。出典は ch32-device-data の実測スクリプト。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FwMode {
    RiscV,
    Arm,
    Unknown(u8),
}

impl FwMode {
    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => FwMode::RiscV,
            1 => FwMode::Arm,
            other => FwMode::Unknown(other),
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            FwMode::RiscV => "riscv",
            FwMode::Arm => "arm",
            FwMode::Unknown(_) => "unknown",
        }
    }
}

/// GetProbeInfo result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProbeInfo {
    pub variant: Variant,
    pub fw_major: u8,
    pub fw_minor: u8,
    /// Present when the probe reports the 4-byte payload form (`major minor variant mode`).
    pub fw_mode: Option<FwMode>,
}

/// en: Known-bad firmware: the probe firmware versions measured to fail, from ch32-device-data
/// `index/link_firmware_issues.csv` (generated into crates/target/generated/link_firmware_issues.csv,
/// whose `basis` column names each measurement). Matched by variant, mode and version; there is
/// no hash check (docs/freeze-decisions.ja.md §12). A row's mode matches when the probe reports the
/// same mode or none / an unknown one. The message is the row's symptom and the version measured
/// to work.
/// ja: 既知の不良の firmware。ch32-device-data の `index/link_firmware_issues.csv`(根拠は生成表の
/// `basis` 列)を variant・mode・版で照合する。hash では照合しない。probe が mode を返さない・未知の
/// mode のときは mode を問わず当てる。文面は表の symptom と動く版から作る。
pub fn known_bad_firmware(
    variant: Variant,
    mode: Option<FwMode>,
    major: u8,
    minor: u8,
) -> Option<String> {
    let id = variant.id();
    let mode = match mode {
        Some(FwMode::RiscV) => Some("RISC-V"),
        Some(FwMode::Arm) => Some("ARM"),
        Some(FwMode::Unknown(_)) | None => None,
    };
    ch32rv_target::link_firmware_issues()
        .into_iter()
        .find(|i| {
            i.variant == id
                && (i.major, i.minor) == (major, minor)
                && mode.is_none_or(|m| m == i.mode)
        })
        .map(|i| {
            let fixed = if i.works_in.is_empty() {
                "no version measured to work yet".to_owned()
            } else {
                format!("{} works", i.works_in)
            };
            format!(
                "{} ({}) {} firmware {}.{} (v{}) has a known defect (measured with {} on {}): {}; {fixed}",
                i.device,
                i.mcu,
                i.mode,
                i.major,
                i.minor,
                i.wcfg_version,
                i.tool,
                i.target,
                i.symptom
            )
        })
}

/// An opened WCH-Link (RISC-V mode) session.
/// en: Families whose chip the Link's soft reset (Reset 0x01) does not reset: CH32M030 (0x8E),
/// measured with a WCH-LinkE 2.22 on 2026-11-13. ja: Link の soft reset で reset されない family。
fn link_reset_misses(family_byte: u8) -> bool {
    family_byte == 0x8E
}

pub struct WchLink {
    selected_hart: u32,
    /// See [`WchLink::set_first_hart_only`].
    first_hart_only: bool,
    /// Family byte of the last AttachChip answer (decides how [`WchLink::soft_reset`] resets).
    attached_family: Option<u8>,
    iface: UsbInterface,
    timeout: Duration,
}

impl WchLink {
    /// en: Open a WCH-Link in RISC-V mode (VID 1a86, PID 8010), claiming interface 0 and the
    /// command endpoints. DAP/IAP-mode devices are rejected with `NotRiscvMode`.
    /// ja: RISC-V mode の WCH-Link を開く(interface 0 と command endpoint を claim)。
    /// DAP/IAP mode の device は `NotRiscvMode` で拒否する。
    pub fn open(dev: &UsbDeviceInfo) -> Result<Self, WchLinkError> {
        if dev.vid() != VID_WCH || dev.pid() != PID_LINK_RISCV {
            return Err(WchLinkError::NotRiscvMode(dev.usb_id()));
        }
        let iface = dev.open_interface(0, EP_OUT, EP_IN)?;
        Ok(Self {
            iface,
            timeout: DEFAULT_TIMEOUT,
            selected_hart: 0,
            first_hart_only: false,
            attached_family: None,
        })
    }

    /// Select an H417 hart within the current attach session. Core 0 keeps the legacy path.
    pub fn select_hart(&mut self, hart: u32) -> Result<(), DmiError> {
        if hart > 1 {
            return Err(DmiError::OperationFailed(
                "only hart 0/1 is supported".into(),
            ));
        }
        if self.dmi_read(0x16)? & (1 << 12) != 0 {
            return Err(DmiError::OperationFailed("abstract command is busy".into()));
        }
        let value = 1 | (hart << 16);
        self.dmi_write(0x10, value)?;
        let readback = self.dmi_read(0x10)?;
        if readback & 0x03ff_ffc1 != value || self.dmi_read(0x11)? & 0x0000_f000 != 0 {
            return Err(DmiError::OperationFailed(
                "hart selection unavailable or rejected".into(),
            ));
        }
        self.selected_hart = hart;
        Ok(())
    }

    /// The hart the DMI operations address (0 unless [`Self::select_hart`] chose another).
    pub fn selected_hart(&self) -> u32 {
        self.selected_hart
    }

    /// en: Core 0 is held at its reset vector, so a CH32H417's core 1 sleeps until core 0 wakes it:
    /// the debug module takes core 0 for the only hart. DMSTATUS says "running" of the sleeping
    /// core, and halting it with the other harts, as is usual around a register access, left the
    /// debug pins unanswered until the power was cut (2026-12-29).
    /// ja: core 0 が reset vector で止まっていて、H417 の core 1 は起こされるまで眠っている間。
    /// DM は core 0 だけを hart とみなす。眠っている core 1 も DMSTATUS では running に見え、ほかの
    /// hart と同じに止めると、電源を切るまでデバッグの端子が応えなくなった。
    pub fn set_first_hart_only(&mut self, on: bool) {
        self.first_hart_only = on;
    }

    pub fn set_timeout(&mut self, timeout: Duration) {
        self.timeout = timeout;
    }

    /// en: Send one framed command (`0x81 cmd len payload`) and parse the reply
    /// (`0x82 cmd len payload`; an `0x81`-headed reply is a probe-side error).
    /// ja: フレーム化コマンドを 1 往復する。応答先頭 `0x81` は probe 側エラー。
    fn command(&mut self, req: &Request) -> Result<Vec<u8>, WchLinkError> {
        if req.payload.len() > 60 {
            return Err(WchLinkError::PayloadTooLong(req.payload.len()));
        }
        let tx = req.frame();
        let written = self.iface.write(&tx, self.timeout)?;
        if written != tx.len() {
            return Err(WchLinkError::ShortWrite {
                written,
                expected: tx.len(),
            });
        }
        let mut rx = [0u8; 64];
        let n = self.iface.read(&mut rx, self.timeout)?;
        if n < 3 || n != rx[2] as usize + 3 {
            return Err(WchLinkError::UnexpectedResponse(rx[..n].to_vec()));
        }
        if rx[0] == 0x81 {
            return Err(WchLinkError::Protocol {
                reason: rx[1],
                raw: rx[..n].to_vec(),
            });
        }
        if rx[0] != 0x82 || rx[1] != req.cmd {
            return Err(WchLinkError::UnexpectedResponse(rx[..n].to_vec()));
        }
        Ok(rx[3..n].to_vec())
    }

    /// en: GetProbeInfo (`0x81 0x0d 0x01 0x01`): firmware version and hardware variant.
    /// Status: verified against live Link(CH549) + LinkE on 2026-09-01.
    /// ja: GetProbeInfo。firmware 版と型番。2026-09-01 に実機 Link + LinkE で検証済み。
    ///
    /// en: The first command of every connection. A host killed in the middle of a command leaves
    /// its reply in the probe, and the next host then reads that, or its own reply cut to the
    /// other's length (`82 0d 04 02`, `ff`; CH549 Links, 1 in 40 kills). What is left is read
    /// away and the question asked again.
    /// ja: 接続ごとの最初のコマンド。途中で強制終了されたホストの返事が probe に残っていると、次の
    /// ホストはそれか、その長さに切れた自分の返事を読む(CH549 の Link で、40 回に 1 回)。残りを
    /// 読み捨てて聞き直す。
    pub fn probe_info(&mut self) -> Result<ProbeInfo, WchLinkError> {
        let mut answer = self.probe_info_once();
        for _ in 0..3 {
            if !matches!(answer, Err(WchLinkError::UnexpectedResponse(_))) {
                break;
            }
            let mut left = [0u8; 64];
            for _ in 0..8 {
                if self
                    .iface
                    .read(&mut left, Duration::from_millis(20))
                    .is_err()
                {
                    break;
                }
            }
            answer = self.probe_info_once();
        }
        answer
    }

    fn probe_info_once(&mut self) -> Result<ProbeInfo, WchLinkError> {
        let payload = self.command(&Request::probe_info())?;
        if payload.len() < 3 {
            return Err(WchLinkError::UnexpectedResponse(payload));
        }
        Ok(ProbeInfo {
            fw_major: payload[0],
            fw_minor: payload[1],
            variant: Variant::from_u8(payload[2]),
            fw_mode: payload.get(3).copied().map(FwMode::from_u8),
        })
    }

    /// en: Bench diagnostics only: one bounded raw read from the data IN endpoint, to see what a
    /// probe leaves behind. Not part of any protocol path. ja: ベンチ診断専用。data IN を 1 回だけ
    /// 生で読む(何が残っているかを見る)。プロトコル経路では使わない。
    #[doc(hidden)]
    pub fn debug_read_data(
        &mut self,
        buf: &mut [u8],
        timeout: Duration,
    ) -> Result<usize, WchLinkError> {
        self.iface.open_data_endpoints(DATA_EP_OUT, DATA_EP_IN)?;
        Ok(self.iface.read_data(buf, timeout)?)
    }

    /// en: SetSpeed (`0x81 0x0c 0x02 family speed`). Before the first attach the family is
    /// unknown; probe-rs sends 0x01 (CH32V103) as the placeholder and so do we.
    /// ja: SetSpeed。初回 attach 前は family 不明のため、probe-rs と同じく 0x01 を送る。
    pub fn set_speed(&mut self, family_byte: u8, speed: Speed) -> Result<(), WchLinkError> {
        let _ack = self.command(&Request::set_speed(family_byte, speed))?;
        Ok(())
    }

    /// en: AttachChip (`0x81 0x0d 0x01 0x02`): response payload is
    /// `[family, chip_id_be32]` (5 bytes). Bits `[7:4]` of the chip id are the silicon
    /// revision (don't-care when matching).
    /// ja: AttachChip。応答 payload は `[family, chip_id_be32]` の 5 byte。chip id の
    /// `[7:4]` は silicon revision(照合時 don't-care)。
    pub fn attach_chip(&mut self) -> Result<AttachInfo, WchLinkError> {
        let payload = self.command(&Request::attach_chip())?;
        if payload.len() != 5 {
            return Err(WchLinkError::UnexpectedResponse(payload));
        }
        self.attached_family = Some(payload[0]);
        Ok(AttachInfo {
            family_byte: payload[0],
            chip_id: u32::from_be_bytes([payload[1], payload[2], payload[3], payload[4]]),
        })
    }

    /// en: DmiOp (`0x81 0x08 0x06 addr data_be32 op`): one DMI transaction on the target's
    /// debug transport. op = 0 nop / 1 read / 2 write. Reply is `[addr, data_be32, status]`.
    /// Status: attested (probe-rs / wlink); verified against a live target on 2026-09-01.
    /// ja: DmiOp。target debug transport への 1 トランザクション。op=0 nop/1 read/2 write。
    /// 応答は `[addr, data_be32, status]`。実機で検証済み。
    pub fn dmi_op(&mut self, addr: u8, data: u32, op: u8) -> Result<DmiReply, WchLinkError> {
        let resp = self.command(&Request::dmi_op(addr, data, op))?;
        if resp.len() != 6 {
            return Err(WchLinkError::UnexpectedResponse(resp));
        }
        Ok(DmiReply {
            addr: resp[0],
            data: u32::from_be_bytes([resp[1], resp[2], resp[3], resp[4]]),
            status: DmiStatus::from_u8(resp[5]),
        })
    }

    /// en: DetachChip (`0x81 0x0d 0x01 0xff`), aka OptEnd / clear-state. Releases the held
    /// target core; also used to clear probe state before a session (board-identify).
    /// ja: DetachChip。掴んでいる target core を解放する。セッション前の状態クリアにも使う。
    pub fn detach_chip(&mut self) -> Result<(), WchLinkError> {
        let _ = self.command(&Request::detach_chip())?;
        self.selected_hart = 0;
        self.first_hart_only = false;
        Ok(())
    }

    /// en: Set the target debug speed (family placeholder 0x01 for a pre-attach session).
    /// ja: target debug 速度を設定する(attach 前は family placeholder 0x01)。
    pub fn set_speed_default(&mut self, speed: Speed) -> Result<(), WchLinkError> {
        self.set_speed(0x01, speed)
    }

    /// en: RedetectChip (`0x81 0x0d 0x01 0x03`): makes the probe re-establish its target
    /// WITHOUT resetting it (verified via the debug module's sticky havereset bits by
    /// board-identify). Clears the LinkE corrupted-readback state.
    /// ja: RedetectChip。target を reset せずに probe の把握し直しを行わせる(havereset の
    /// sticky bit で board-identify が実測確認)。LinkE の壊れ読み値の解消に使う。
    pub fn redetect_chip(&mut self) -> Result<(), WchLinkError> {
        let _ = self.command(&Request::redetect_chip())?;
        Ok(())
    }

    // ---- Flash programming (wch-protocols protocols/pc-to-link.ja.md#flash, from wlink) ----

    /// Send a command and return the first payload byte (Program/ConfigChip replies).
    fn command_u8(&mut self, req: &Request) -> Result<u8, WchLinkError> {
        let resp = self.command(req)?;
        resp.first()
            .copied()
            .ok_or(WchLinkError::UnexpectedResponse(resp))
    }

    /// en: Check read-protection state (ConfigChip 0x01). 1 = protected, 2 = unprotected.
    /// ja: 読み出し保護状態を確認(ConfigChip 0x01)。1=保護、2=非保護。
    pub fn check_read_protect(&mut self) -> Result<u8, WchLinkError> {
        self.command_u8(&Request::check_read_protect())
    }

    /// en: Unprotect flash (ConfigChip 0x02). Only meaningful when currently protected: the
    /// probe firmware mass-erases the option-byte page, so wlink skips it otherwise.
    /// ja: 保護解除(ConfigChip 0x02)。保護時のみ実行する。
    pub fn unprotect_if_needed(&mut self) -> Result<(), WchLinkError> {
        if self.check_read_protect()? == 0x01 {
            let _ = self.command_u8(&Request::unprotect())?;
            self.detach_chip()?;
            let _ = self.attach_chip()?;
        }
        Ok(())
    }

    /// en: Whole-chip flash erase (Program 0x01) followed by a fresh attach. The caller must
    /// have attached first.
    /// ja: chip 全体の flash 消去(Program 0x01)後に再 attach。
    pub fn erase_flash(&mut self) -> Result<(), WchLinkError> {
        let _ = self.command_u8(&Request::erase_flash())?;
        let _ = self.attach_chip()?;
        Ok(())
    }

    /// en: Program `data` to `address` via the flash loader stub (wlink `write_flash`).
    /// Sequence: SetWriteMemoryRegion -> WriteFlashOP -> upload stub on the data EP ->
    /// confirm 0x07 -> WriteFlash -> stream chunks on the data EP, checking each ack ->
    /// End. `progress(done)` is called after each chunk.
    /// ja: flash loader stub 経由で `data` を `address` へ書く(wlink `write_flash`)。
    pub fn write_flash(
        &mut self,
        addr: u32,
        data: &[u8],
        params: &FlashParams,
        mut progress: impl FnMut(u64),
    ) -> Result<(), WchLinkError> {
        self.iface.open_data_endpoints(DATA_EP_OUT, DATA_EP_IN)?;
        if params.supports_protect {
            self.unprotect_if_needed()?;
        }

        // SetWriteMemoryRegion (cmd 0x01): start_addr BE32 + len BE32.
        let _ = self.command(&Request::set_write_memory_region(addr, data.len() as u32))?;

        // WriteFlashOP (Program 0x05), then upload the stub on the data endpoint.
        let _ = self.command_u8(&Request::write_flash_op())?;
        self.write_data_padded(params.stub, params.data_packet_size)?;

        // Confirm (Program 0x07) — must echo 0x07.
        let n = self.command_u8(&Request::write_flash_confirm())?;
        if n != 0x07 {
            return Err(WchLinkError::UnexpectedResponse(vec![n]));
        }

        // WriteFlash (Program 0x02), then stream data chunks, checking each ack.
        let _ = self.command_u8(&Request::write_flash())?;
        let mut done = 0u64;
        for chunk in data.chunks(params.write_pack_size) {
            self.write_data_padded(chunk, params.data_packet_size)?;
            // en: Read the ack into a whole USB packet, not the 4 bytes it nominally is. A bulk IN
            // request is rounded up to the endpoint's packet size anyway, so a 4-byte buffer means
            // asking for 64 bytes and then failing if 64 arrive - the data is thrown away and the
            // flash aborts mid-image (`device returned 64 bytes, buffer is 4`). Taking the packet
            // and reading the first 4 bytes cannot lose anything.
            // ja: ack は名目 4 byte だが、USB packet 丸ごと受けられる buffer で読む。bulk IN の要求は
            // どうせ packet サイズへ切り上げられるので、4 byte buffer は「64 byte 要求して 64 byte
            // 来たら失敗」を意味し、そのデータを捨てて image の途中で flash が止まる。packet ごと
            // 受けて先頭 4 byte を読めば取りこぼしが起きない。
            let mut ack = [0u8; MAX_BULK_PACKET];
            let got = self.iface.read_data(&mut ack, self.timeout)?;
            // Ack looks like `41 01 01 04`; byte 3 == 0x04 means the chunk landed.
            if got < 4 || ack[3] != 0x04 {
                return Err(WchLinkError::UnexpectedResponse(ack[..got].to_vec()));
            }
            done += chunk.len() as u64;
            progress(done);
        }

        let _ = self.command_u8(&Request::write_flash_end())?;
        Ok(())
    }

    /// Write `data` to the data endpoint, padding the final packet to `packet_size` with 0xff.
    fn write_data_padded(&mut self, data: &[u8], packet_size: usize) -> Result<(), WchLinkError> {
        for chunk in data.chunks(packet_size) {
            if chunk.len() == packet_size {
                self.iface.write_data(chunk, self.timeout)?;
            } else {
                let mut padded = vec![0xffu8; packet_size];
                padded[..chunk.len()].copy_from_slice(chunk);
                self.iface.write_data(&padded, self.timeout)?;
            }
        }
        Ok(())
    }

    /// en: Fast bulk memory read via the WCH-Link (SetReadMemoryRegion + Program ReadMemory +
    /// bulk from the data endpoint) - the read counterpart of [`Self::write_flash`], far faster than
    /// word-by-word DMI reads over a high-latency link (usbipd, the Windows WCH-driver ioctl path).
    /// Works for any readable address (flash / system / RAM) and any byte alignment: the probe
    /// transfers whole words, so the request is widened to the enclosing word-aligned window and
    /// trimmed back (an unaligned start handed to the probe directly comes back scrambled -
    /// measured while draining an RTT ring from an odd read offset). The chip must be attached.
    /// The link returns each 32-bit word byte-reversed; this restores LE.
    /// ja: WCH-Link の高速バルク read(SetReadMemoryRegion + ReadMemory + data EP からバルク)。
    /// word 単位 DMI read より桁違いに速い(usbipd / Windows の ioctl 経路で顕著)。probe は word
    /// 単位で転送するので、要求を word 境界の窓に広げて読み、端を切り落として返す(非整列の先頭を
    /// そのまま渡すと化ける。RTT リングを奇数 offset から汲んで実測)。
    pub fn read_mem(&mut self, addr: u32, len: u32) -> Result<Vec<u8>, WchLinkError> {
        let start = addr & !3;
        let skip = (addr - start) as usize;
        let len4 = (skip as u32 + len).div_ceil(4) * 4;
        self.iface.open_data_endpoints(DATA_EP_OUT, DATA_EP_IN)?;
        // en: One SetReadMemoryRegion + ReadMemory per window of at most READ_WINDOW bytes, so no
        // single transfer can outlive the transport timeout. The probe streams slowly over usbipd -
        // measured 2026-09-16: WCH-LinkE ~56 KB/s (64 KiB in 1.17 s, 128 KiB in 2.32 s, 192 KiB and
        // up time out at 3 s), CH549 Link ~11 KB/s (32 KiB in 2.93 s, 64 KiB times out). A request
        // that timed out was cancelled host-side while the probe kept streaming, and the rest of
        // that stream surfaced as stale data in whatever read came next: a dump shifted by exactly
        // 64 bytes (silently), or a flash-write ack read that got image bytes instead
        // (`unexpected response: [ff x 64]`), which aborted the write and left *its* last real ack
        // queued for the run after - the strictly alternating failures seen on the CH549. This is
        // the single defect behind all of those; 16 KiB is ~1.5 s on the slowest probe, and the
        // extra command pair per window is negligible against the stream time.
        // ja: READ_WINDOW byte ごとに SetReadMemoryRegion + ReadMemory を発行し、1 転送が transport
        // timeout を越えないようにする。probe は usbipd 越しでは遅い — 2026-09-16 実測: LinkE ~56 KB/s
        // (64 KiB 1.17 s / 128 KiB 2.32 s / 192 KiB 以上は 3 s で timeout)、CH549 ~11 KB/s(32 KiB 2.93 s /
        // 64 KiB は timeout)。timeout した要求は host 側で cancel されるが probe は送り続け、残りが次の
        // read に stale data として現れていた: dump がちょうど 64 byte ずれる(無言)、あるいは flash の
        // ack 読みが image のバイトを掴む(`unexpected response: [ff x 64]`)→ 書込が abort し、受信済み
        // chunk の ack が次回へ残る → CH549 で成功/失敗が厳密に交互。これら全部の唯一の原因。16 KiB は
        // 最遅の probe で ~1.5 s、窓ごとのコマンド 1 往復はストリーム時間に対して無視できる。
        const READ_WINDOW: u32 = 16 * 1024;
        let mut buf = Vec::with_capacity(len4 as usize);
        let mut off = 0u32;
        while off < len4 {
            let want = READ_WINDOW.min(len4 - off);
            // SetReadMemoryRegion (cmd 0x03): start_addr BE32 + len BE32.
            let _ = self.command(&Request::set_read_memory_region(start + off, want))?;
            // Program ReadMemory (0x0c), then stream `want` bytes from the data endpoint.
            let _ = self.command(&Request::read_memory())?;
            let mut window = vec![0u8; want as usize];
            let mut got = 0usize;
            while got < window.len() {
                let n = self.iface.read_data(&mut window[got..], self.timeout)?;
                if n == 0 {
                    return Err(WchLinkError::UnexpectedResponse(Vec::new()));
                }
                got += n;
            }
            buf.extend_from_slice(&window);
            off += want;
        }
        // Each 32-bit word comes back byte-reversed; swap to little-endian in place.
        let mut i = 0;
        while i + 4 <= buf.len() {
            buf.swap(i, i + 3);
            buf.swap(i + 1, i + 2);
            i += 4;
        }
        buf.drain(..skip);
        buf.truncate(len as usize);
        Ok(buf)
    }

    /// en: Control the WCH-LinkE target-power output (SetPower, cmd 0x0d): 3.3V on=`09`/off=`0a`,
    /// 5V on=`0b`/off=`0c`. The probe acknowledges all four, but a WCH-LinkE fw 2.22 was measured
    /// keeping 3V3 at 3.24 V after `0a` and after `0c` (wch-protocols pc-to-link §7). WCH-LinkE only - the caller must check the variant (the CH549 Link has
    /// no power output: fw 2.12 acknowledges `0a` / `0c`, and the CH32V103 on the same board ran on
    /// through 2 s of each, 2026-10-30). ja: WCH-LinkE の target 給電出力を制御(SetPower)。LinkE 限定。
    pub fn set_power(&mut self, rail_5v: bool, on: bool) -> Result<(), WchLinkError> {
        let _ = self.command(&Request::set_power(rail_5v, on))?;
        Ok(())
    }

    /// en: Switch a WCH-LinkE from RISC-V mode to DAP/ARM mode (`81 ff 01 41`). The probe
    /// re-enumerates as PID 0x8012, so this is fire-and-forget (no response is read). LinkE only -
    /// the caller must check the variant first. To switch back, send `81 ff 01 52` to the 0x8012
    /// device's OUT endpoint 0x02. Ref: wlink `switch_from_rv_to_dap` / cjacker/wchlinke-mode-switch.
    /// ja: WCH-LinkE を RISC-V→DAP に切替(`81 ff 01 41`)。probe は PID 0x8012 へ再列挙するので
    /// 応答は読まない。LinkE 限定(呼び出し側で variant 確認)。戻すのは 0x8012 の EP0x02 へ `81 ff 01 52`。
    pub fn switch_to_dap(&mut self) -> Result<(), WchLinkError> {
        let _ = self
            .iface
            .write(&Request::mode_to_dap().frame(), self.timeout);
        Ok(())
    }

    /// en: Enter IAP mode (`81 0f 01 01`) - the probe reboots into its own bootloader and
    /// re-enumerates as `4348:55e0`, where [`crate::IapDevice`] rewrites its firmware. No reply
    /// is returned (the device leaves immediately), and the target is untouched. LinkE only -
    /// the caller must check the variant first. Verified: WCH-LinkUtility V3.00 capture
    /// (wch-protocols protocols/pc-to-link.ja.md#iap).
    /// ja: IAP mode に入る(`81 0f 01 01`)。probe は自分の bootloader へ再起動し `4348:55e0`
    /// として再列挙する。応答は返らない(即座に device が消える)。target には触れない。
    /// LinkE 限定(呼び出し側で variant 確認)。
    pub fn enter_iap(&mut self) -> Result<(), WchLinkError> {
        let _ = self
            .iface
            .write(&Request::iap_entry().frame(), self.timeout);
        Ok(())
    }

    /// en: Soft reset (Reset 0x01). This is `wlink reset` / the run-after-flash reset. A LinkE
    /// raises `haltreq` and issues a system reset, so the hart comes up halted; the caller resumes
    /// it. On a CH32M030 the Link's reset does not reset the chip (LinkE 2.22: after `flash` the
    /// hart stayed halted in the loader at 0x20000004 and the sketch never started), so there the
    /// Debug Module's `ndmreset` resets it instead, also leaving it halted out of reset.
    /// ja: soft reset(Reset 0x01)。LinkE は haltreq を立てて system reset し、hart は止まって出てくる
    /// (resume は呼び出し側)。CH32M030 では Link の reset が石を reset しない(LinkE 2.22: `flash` の後、
    /// hart は loader の 0x20000004 で止まったまま)ので、DM の `ndmreset` で reset する。
    pub fn soft_reset(&mut self) -> Result<(), WchLinkError> {
        if self.attached_family.is_some_and(link_reset_misses) {
            ch32rv_dmi::DebugModule::new(&mut *self)
                .reset_halt()
                .map_err(|e| WchLinkError::Dmi(e.to_string()))?;
            return Ok(());
        }
        let _ = self.command(&Request::soft_reset())?;
        Ok(())
    }

    /// en: "Clear All Code Flash - By Power off" (EraseCodeFlash `0x0f`): the recovery for a target
    /// a normal attach cannot reach. Requires SetSpeed(family) first. LinkE/LinkW. Despite the
    /// name, a WCH-LinkE fw 2.22 keeps 3V3 up and pulses RST (67 low pulses of ~4 ms over ~2 s,
    /// wch-protocols pc-to-link §7). With RST unwired the power never drops (pc-to-link §7): a healthy target is
    /// halted in ~20 ms and mass-erased; one stopped by an attach answers `0x00` first and erases
    /// on a later attempt, after a reset whose source is not settled.
    /// ja: 「Clear All Code Flash - By Power off」。通常の attach が届かない target の復旧。SetSpeed
    /// (family) が先に要る。名前に反し、LinkE fw 2.22 は 3V3 を切らず RST を pulse する(pc-to-link §7)。
    /// RST 未配線でも電源は落ちない(pc-to-link §7)。正常な target は約 20 ms で halt して全消去、attach で
    /// 止まった target は 1 回目が `0x00` で、出どころ未確定の reset の後の回で消える。
    ///
    /// Returns the probe's status byte. On a CH32X035 (WCH-LinkE fw 2.22) `0x0f` means the erase
    /// took, and `0x00` (after ~2.1 s) that it did not - the first attempt after the target stopped
    /// answering has come back `0x00` and the second `0x0f` (wch-protocols pc-to-link §11; pc-to-link §11 saw
    /// `0x0f` first time).
    /// Other families' answers are not recorded yet.
    /// ja: probe の status byte を返す。X035 では `0x0f` = 消えた、`0x00` = 消えていない(pc-to-link §11)。
    pub fn erase_code_flash_by_power_off(&mut self, family_byte: u8) -> Result<u8, WchLinkError> {
        self.set_speed(family_byte, Speed::default())?;
        let resp = self.command(&Request::erase_code_flash_by_power_off(family_byte))?;
        Ok(resp.first().copied().unwrap_or(0))
    }

    /// en: Enable/disable SDI-print forwarding. Payload is `ee 00` to ENABLE, `ee 01` to
    /// DISABLE (the flag is inverted vs intuition; verified against wlink and a usbmon capture:
    /// `sdi-print enable` sends `81 0d 02 ee 00`). Response byte 0x00 = ok, 0xff = unsupported.
    /// The LinkE then polls the target's DM data registers and forwards to its own CDC. LinkE only.
    /// ja: SDI print forward の有効/無効。payload は enable=`ee 00`、disable=`ee 01`(直感と逆。
    /// wlink と usbmon capture で確認)。応答 byte 0x00=成功、0xff=非対応。LinkE 専用。
    pub fn set_sdi_print_enabled(&mut self, enable: bool) -> Result<(), WchLinkError> {
        let resp = self.command(&Request::sdi_print(enable))?;
        if resp.first() == Some(&0xff) {
            return Err(WchLinkError::UnexpectedResponse(resp));
        }
        Ok(())
    }

    /// en: RstOut (`0x81 0x0d 0x01 0x13` on / `0x14` off): drive the RST pin (the target's
    /// NRST, when wired) low, or release it. From WCH's own OpenOCD (`wlinke.c`
    /// `wlink_rstout`), wch-protocols protocols/pc-to-link.ja.md#cmd-rst-out. The LinkE (fw 2.22) answers `00`; the CH549
    /// Link (fw 2.12) answers `ff` and does nothing, which is [`WchLinkError::Unsupported`].
    /// The sub byte must be the payload's first byte: `0x01 0x13` would be GetProbeInfo.
    /// ja: RstOut。RST の線(配線していれば target の NRST)を low に駆動する / 離す。CH549 の
    /// Link(fw 2.12)は `ff` を返して何もしないので Unsupported。
    pub fn rst_out(&mut self, asserted: bool) -> Result<(), WchLinkError> {
        let reply = self.command(&Request::rst_out(asserted))?;
        if reply == [0xff] {
            return Err(WchLinkError::Unsupported("driving its RST pin (RstOut)"));
        }
        Ok(())
    }

    /// en: "Clear All Code Flash - By RST pin" (EraseCodeFlash `0x08`). Same idea but toggles
    /// NRST instead of power; requires the RST pin wired.
    /// ja: 「Clear All Code Flash - By RST pin」。電源でなく NRST を使う。RST 配線が要る。
    ///
    /// Returns the probe's status byte (not yet measured on hardware).
    /// ja: probe の status byte を返す(実機未測定)。
    pub fn erase_code_flash_by_rst(&mut self, family_byte: u8) -> Result<u8, WchLinkError> {
        self.set_speed(family_byte, Speed::default())?;
        let resp = self.command(&Request::erase_code_flash_by_rst(family_byte))?;
        Ok(resp.first().copied().unwrap_or(0))
    }

    /// en: ChipInfo (`0x81 0x11 0x01 0x05`): flash size, factory UUID, protection flags.
    /// The reply is raw (no `0x82` frame), so this bypasses the framed reader.
    /// ja: ChipInfo。flash 容量・工場 UUID・保護フラグ。応答はフレーム無しの生データ。
    pub fn chip_info(&mut self) -> Result<ChipInfoStatus, WchLinkError> {
        let tx = Request::chip_info().frame();
        let written = self.iface.write(&tx, self.timeout)?;
        if written != tx.len() {
            return Err(WchLinkError::ShortWrite {
                written,
                expected: tx.len(),
            });
        }
        let mut rx = [0u8; 64];
        let n = self.iface.read(&mut rx, self.timeout)?;
        let reply = &rx[..n];
        if n != 20 || reply[0] == 0x00 {
            return Err(WchLinkError::UnexpectedResponse(reply.to_vec()));
        }
        // en: One repeating 32-bit word across the whole reply = corrupted probe readback.
        // ja: 応答全体が同一 32bit word の繰り返しなら probe 側の壊れ読み値。
        if reply.chunks(4).all(|c| c == &reply[0..4]) {
            return Ok(ChipInfoStatus::CorruptedReadback);
        }
        let mut uuid = [0u8; 8];
        uuid.copy_from_slice(&reply[4..12]);
        if uuid == [0u8; 8] || uuid == [0xff; 8] {
            return Ok(ChipInfoStatus::NoAnswer);
        }
        let mut protection_raw = [0u8; 4];
        protection_raw.copy_from_slice(&reply[12..16]);
        Ok(ChipInfoStatus::Ok(ChipInfo {
            flash_bytes: u32::from(u16::from_be_bytes([reply[2], reply[3]])) * 1024,
            uuid,
            protection_raw,
            chip_id_echo: u32::from_be_bytes([reply[16], reply[17], reply[18], reply[19]]),
        }))
    }
}

/// en: [`WchLink`] speaks the DMI transport (docs/architecture.ja.md §2.1: the transport
/// implements DtmAccess, the DM layer stays transport-agnostic). Retries on BUSY.
/// ja: [`WchLink`] を DMI transport として使う。DM 層は transport 非依存のまま。BUSY は再試行。
impl DtmAccess for WchLink {
    fn selected_hart(&self) -> u32 {
        self.selected_hart
    }

    /// en: The attached family's harts: 2 on a CH32H4, 1 on the families known to have one,
    /// unknown otherwise (the debug module counts them then).
    /// ja: attach した family の hart の数。H4 は 2、1 つと分かっている family は 1、ほかは不明。
    fn hart_count(&self) -> Option<u32> {
        if self.first_hart_only {
            return Some(1);
        }
        match self.attached_family? {
            0xC6 => Some(2),
            0x01 | 0x04 | 0x05 | 0x06 | 0x09 | 0x0D | 0x0E | 0x4E | 0x8E | 0xCE => Some(1),
            _ => None,
        }
    }

    fn dmi_read(&mut self, addr: u8) -> Result<u32, DmiError> {
        for _ in 0..8 {
            let r = self
                .dmi_op(addr, 0, 1)
                .map_err(|e| DmiError::Transport(e.to_string()))?;
            match r.status {
                DmiStatus::Busy => continue,
                DmiStatus::Failed => {
                    return Err(DmiError::OperationFailed(
                        "the probe reported a failed debug-module read".into(),
                    ));
                }
                _ => return Ok(r.data),
            }
        }
        Err(DmiError::Timeout)
    }

    fn dmi_write(&mut self, addr: u8, value: u32) -> Result<(), DmiError> {
        for _ in 0..8 {
            let r = self
                .dmi_op(addr, value, 2)
                .map_err(|e| DmiError::Transport(e.to_string()))?;
            match r.status {
                DmiStatus::Busy => continue,
                DmiStatus::Failed => {
                    return Err(DmiError::OperationFailed(
                        "the probe reported a failed debug-module write".into(),
                    ));
                }
                _ => {
                    if addr == 0x10 {
                        self.selected_hart = if value & 1 == 0 {
                            0
                        } else {
                            ((value >> 16) & 0x3ff) | (((value >> 6) & 0x3ff) << 10)
                        };
                    }
                    return Ok(());
                }
            }
        }
        Err(DmiError::Timeout)
    }

    fn dmi_nop(&mut self) -> Result<(), DmiError> {
        self.dmi_op(0, 0, 0)
            .map(|_| ())
            .map_err(|e| DmiError::Transport(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variant_from_u8() {
        assert_eq!(Variant::from_u8(1), Variant::Ch549);
        assert_eq!(Variant::from_u8(2), Variant::LinkE);
        assert_eq!(Variant::from_u8(0x12), Variant::LinkE); // observed alias
        assert_eq!(Variant::from_u8(3), Variant::LinkS);
        assert_eq!(Variant::from_u8(4), Variant::DapLink);
        assert_eq!(Variant::from_u8(5), Variant::LinkW);
        assert_eq!(Variant::from_u8(0x85), Variant::LinkW); // observed alias
        assert_eq!(Variant::from_u8(0x77), Variant::Unknown(0x77));
    }

    #[test]
    fn variant_name_includes_unknown_byte() {
        assert_eq!(Variant::LinkE.name(), "WCH-LinkE");
        assert_eq!(Variant::Ch549.name(), "WCH-Link(CH549)");
        assert!(Variant::Unknown(0x77).name().contains("0x77"));
    }

    #[test]
    fn family_names() {
        assert_eq!(family_name(0x06), Some("CH32V30x"));
        assert_eq!(family_name(0x09), Some("CH32V003"));
        assert_eq!(family_name(0x0E), Some("CH32L103"));
        assert_eq!(family_name(0xCE), Some("CH32V205"));
        assert_eq!(family_name(0xE6), Some("CH32X315"));
        assert_eq!(family_name(0xFF), None);
    }

    #[test]
    fn known_bad_is_only_ch549_2_11() {
        let rv = Some(FwMode::RiscV);
        let msg = known_bad_firmware(Variant::Ch549, rv, 2, 11).unwrap_or_default();
        assert!(
            msg.starts_with("WCH-Link (CH549) RISC-V firmware 2.11 (v31)"),
            "{msg}"
        );
        assert!(
            msg.contains("halted") && msg.ends_with("2.12 works"),
            "{msg}"
        );
        assert!(known_bad_firmware(Variant::Ch549, None, 2, 11).is_some());
        assert!(known_bad_firmware(Variant::Ch549, Some(FwMode::Unknown(7)), 2, 11).is_some());
        assert!(known_bad_firmware(Variant::Ch549, Some(FwMode::Arm), 2, 11).is_none());
        assert!(known_bad_firmware(Variant::Ch549, rv, 2, 12).is_none());
        assert!(known_bad_firmware(Variant::LinkE, rv, 2, 11).is_none());
        assert!(known_bad_firmware(Variant::LinkE, None, 2, 22).is_none());
        assert!(known_bad_firmware(Variant::LinkE, rv, 2, 12).is_none());
        assert_eq!(Variant::LinkE.id(), "linke");
        assert_eq!(Variant::Ch549.id(), "link-ch549");
    }

    /// The device -> variant mapping (ch32rv_target::LINK_VARIANTS) names exactly the known variants.
    #[test]
    fn link_variants_cover_every_variant() {
        let known = [
            Variant::Ch549,
            Variant::LinkE,
            Variant::LinkS,
            Variant::DapLink,
            Variant::LinkW,
        ];
        for v in known {
            assert!(
                ch32rv_target::link_device(&v.id()).is_some(),
                "{} has no device in LINK_VARIANTS",
                v.id()
            );
        }
        // Probes no variant byte tells apart: their images are known, and refused on any probe.
        let undetected = ["linke-v307"];
        for (device, mcu, id) in ch32rv_target::LINK_VARIANTS {
            assert!(
                known.iter().any(|v| v.id() == *id) || undetected.contains(id),
                "{device}/{mcu} maps to `{id}`, which is no Variant"
            );
        }
    }

    #[test]
    fn fw_mode_from_u8() {
        assert_eq!(FwMode::from_u8(0), FwMode::RiscV);
        assert_eq!(FwMode::from_u8(1), FwMode::Arm);
        assert_eq!(FwMode::from_u8(9), FwMode::Unknown(9));
        assert_eq!(FwMode::RiscV.as_str(), "riscv");
        assert_eq!(FwMode::Arm.as_str(), "arm");
    }
}
