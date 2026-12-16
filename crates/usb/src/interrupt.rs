//! en: One interrupt OUT/IN endpoint pair on a claimed interface, for a HID-class device that the
//! OS gives no HID node: WeAct's CH32H417 IAP bootloader (`1a86:fe17`) is HID by class, but Linux
//! binds no usbhid to it (no hidraw appears), so its 64-byte reports are moved on the endpoints
//! directly.
//! ja: claim した interface の割り込み OUT/IN の組。OS が HID の口を作らない HID class の device
//! 向け(WeAct の CH32H417 IAP、`1a86:fe17`。Linux では usbhid が付かず hidraw が出ない)。

use std::time::Duration;

use nusb::MaybeFuture;
use nusb::transfer::{Buffer, In, Interrupt, Out};

use crate::device::{UsbDeviceInfo, UsbError, classify_open_error};

/// An interrupt OUT/IN pair, its interface claimed (a kernel driver detached where one is bound).
pub struct InterruptPipe {
    _iface: nusb::Interface,
    out: nusb::Endpoint<Interrupt, Out>,
    inp: nusb::Endpoint<Interrupt, In>,
}

impl InterruptPipe {
    /// en: Open `dev`, claim `interface` (detaching a kernel driver) and its interrupt endpoints.
    /// ja: device を開き、interface(kernel driver は外す)と割り込み endpoint を取る。
    pub fn open(
        dev: &UsbDeviceInfo,
        interface: u8,
        ep_out: u8,
        ep_in: u8,
    ) -> Result<InterruptPipe, UsbError> {
        let info = dev
            .nusb_info()
            .ok_or_else(|| UsbError::Open("a replayed device has no interrupt endpoints".into()))?;
        let device = info.open().wait().map_err(classify_open_error)?;
        let iface = crate::device::claim_settled_with(&device, interface, true)
            .map_err(classify_open_error)?;
        let out = iface
            .endpoint::<Interrupt, Out>(ep_out)
            .map_err(|_| UsbError::Endpoint(ep_out))?;
        let inp = iface
            .endpoint::<Interrupt, In>(ep_in)
            .map_err(|_| UsbError::Endpoint(ep_in))?;
        Ok(InterruptPipe {
            _iface: iface,
            out,
            inp,
        })
    }

    /// One OUT transfer.
    pub fn write(&mut self, data: &[u8], timeout: Duration) -> Result<(), UsbError> {
        let mut buf = Buffer::new(data.len());
        buf.extend_from_slice(data);
        self.out.submit(buf);
        let Some(c) = self.out.wait_next_complete(timeout) else {
            self.out.cancel_all();
            let _ = self.out.wait_next_complete(Duration::from_millis(100));
            return Err(UsbError::Timeout);
        };
        c.status.map_err(|e| UsbError::Transfer(e.to_string()))
    }

    /// en: One IN transfer of up to `max` bytes; `Ok(None)` when nothing came within `timeout`.
    /// ja: IN を 1 回(最大 `max` バイト)。`timeout` の内に来なければ `Ok(None)`。
    pub fn read(&mut self, max: usize, timeout: Duration) -> Result<Option<Vec<u8>>, UsbError> {
        let mp = self.inp.max_packet_size().max(1);
        self.inp.submit(Buffer::new(max.div_ceil(mp) * mp));
        let Some(c) = self.inp.wait_next_complete(timeout) else {
            self.inp.cancel_all();
            let _ = self.inp.wait_next_complete(Duration::from_millis(100));
            return Ok(None);
        };
        c.status.map_err(|e| UsbError::Transfer(e.to_string()))?;
        Ok(Some(c.buffer[..c.actual_len].to_vec()))
    }
}
