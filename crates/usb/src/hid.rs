//! en: HID feature reports over the USB node, for a HID device whose hidraw node cannot be opened
//! (Linux: no udev rule for it) but whose USB node can: the interface is taken from the kernel's
//! HID driver and GET_REPORT / SET_REPORT go as class control requests (HID 1.11 §7.2). Used for
//! the HID serial (`monitor --source hid`, and asking an application for its bootloader); the
//! kernel's driver comes back when the device re-enumerates or is plugged again.
//! ja: USB ノード経由の HID feature 報告。hidraw は開けないが USB ノードは開ける HID 機器向け
//! (Linux で udev 規則が無い)。interface をカーネルの HID ドライバから外し、class の制御要求で
//! GET_REPORT / SET_REPORT を送る。HID のシリアル(monitor と bootloader の依頼)に使う。

use std::time::Duration;

use nusb::MaybeFuture;
use nusb::transfer::{ControlIn, ControlOut, ControlType, Recipient};

use crate::device::{UsbDeviceInfo, UsbError, classify_open_error};

const GET_REPORT: u8 = 0x01;
const SET_REPORT: u8 = 0x09;
/// wValue high byte: the report type (3 = feature).
const FEATURE: u16 = 0x0300;
const TIMEOUT: Duration = Duration::from_millis(200);

/// One HID interface of a device, taken from its kernel driver.
pub struct HidControl {
    iface: nusb::Interface,
    number: u8,
}

impl HidControl {
    /// en: Open `dev` and claim its interface `number` (detaching the kernel's HID driver).
    /// ja: `dev` を開き、interface `number` を取る(カーネルの HID ドライバを外す)。
    pub fn open(dev: &UsbDeviceInfo, number: u8) -> Result<HidControl, UsbError> {
        let info = dev
            .nusb_info()
            .ok_or_else(|| UsbError::Open("a replayed device has no HID interface".into()))?;
        let device = info.open().wait().map_err(classify_open_error)?;
        let iface = device
            .detach_and_claim_interface(number)
            .wait()
            .map_err(classify_open_error)?;
        Ok(HidControl { iface, number })
    }

    /// GET_REPORT(feature, report ID 0) of `len` bytes.
    pub fn get_feature(&self, len: u16) -> Result<Vec<u8>, UsbError> {
        self.iface
            .control_in(
                ControlIn {
                    control_type: ControlType::Class,
                    recipient: Recipient::Interface,
                    request: GET_REPORT,
                    value: FEATURE,
                    index: u16::from(self.number),
                    length: len,
                },
                TIMEOUT,
            )
            .wait()
            .map_err(|e| UsbError::Transfer(e.to_string()))
    }

    /// SET_REPORT(feature, report ID 0).
    pub fn set_feature(&self, data: &[u8]) -> Result<(), UsbError> {
        self.iface
            .control_out(
                ControlOut {
                    control_type: ControlType::Class,
                    recipient: Recipient::Interface,
                    request: SET_REPORT,
                    value: FEATURE,
                    index: u16::from(self.number),
                    data,
                },
                TIMEOUT,
            )
            .wait()
            .map_err(|e| UsbError::Transfer(e.to_string()))
    }
}
