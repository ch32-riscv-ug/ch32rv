//! en: `boot iap`: WeAct's IAP bootloader on the CH32H417 Logic Analyzer V2 (`1a86:fe17`,
//! `ch32rv_boot::weact_iap`). The board is entered from what runs on it - an ArduinoCore-CH32RV
//! sketch (1200 bps touch / DFU_DETACH), WeAct's logic analyzer (`1a86:5537`, bulk `0xAE`) or
//! its USB-UART + DAP (`1a86:5540`, its CDC opened at 2048 baud) - or found already in the
//! bootloader (KEY held at power-on), then a slot is erased, written and verified in one pass.
//! ja: `boot iap`。WeAct のロジアナ V2 の IAP。走っているもの(スケッチ・純正ロジアナ・純正の
//! USB-UART + DAP)から入れるか、既に IAP に居るものを使い、スロットを消し・書き・照合する。

use std::process::ExitCode;
use std::time::{Duration, Instant};

use ch32rv_boot::weact_iap::{
    self, DAP_APP_ENTRY_BAUD, DAP_APP_ID, IAP_ID, IapError, LA_APP_ENTER_IAP, LA_APP_ID, Phase,
    SLOT_BASES, SLOT_SIZE,
};
use ch32rv_contract::policy::EraseMode;
use ch32rv_contract::{ErrorKind, ResultEnvelope};
use ch32rv_usb::UsbDeviceInfo;
use serde_json::{Value, json};

use crate::args::Cli;
use crate::cmd_probe::fail;

/// The discovery's address for the board, by USB position (bootloader or application alike).
pub(crate) const IAP_SCHEME: &str = "ch32rv-iap://";

/// What the IAP bootloader is entered with when it is not up.
const ENTRY_HINT: &str = "hold KEY while powering the board to bring up its IAP bootloader (1a86:fe17), or pick the port of what runs on it (WeAct's logic analyzer 1a86:5537, its USB-UART + DAP 1a86:5540, or a sketch's serial port)";

fn is_iap(d: &UsbDeviceInfo) -> bool {
    (d.vid(), d.pid()) == IAP_ID
}

fn is_stock_app(d: &UsbDeviceInfo) -> bool {
    [LA_APP_ID, DAP_APP_ID].contains(&(d.vid(), d.pid()))
}

/// en: The IDE's ports for this board: its IAP bootloader and WeAct's two applications, as
/// `ch32rv-iap://<topology>` (a sketch of ours is the application port `ch32rv-app://`).
/// Nothing is opened. ja: IDE のポート。IAP と純正の 2 つのアプリを `ch32rv-iap://` で出す
/// (うちのスケッチは `ch32rv-app://`)。何も開かない。
pub(crate) fn iap_ports() -> Vec<Value> {
    let devs = ch32rv_usb::enumerate().unwrap_or_default();
    let mut out = Vec::new();
    for d in &devs {
        let what = match (d.vid(), d.pid()) {
            IAP_ID => "IAP bootloader",
            LA_APP_ID => "logic analyzer",
            DAP_APP_ID => "USB-UART + DAP",
            _ => continue,
        };
        let t = d.topology();
        let position = t.rsplit('-').next().unwrap_or(&t).to_owned();
        out.push(json!({
            "address": format!("{IAP_SCHEME}{t}"),
            "label": format!("WeAct Logic Analyzer V2 {what} (USB {position})"),
            "protocol": "ch32rv-iap",
            "protocolLabel": "WeAct CH32H417 IAP (USB)",
            "hardwareId": t,
            "properties": {
                "vid": format!("0x{:04x}", d.vid()),
                "pid": format!("0x{:04x}", d.pid()),
                "serialNumber": d.serial().unwrap_or(""),
                "topology": t,
            },
        }));
    }
    out
}

/// What `--device` led to.
enum Found {
    /// The bootloader is up.
    Iap(UsbDeviceInfo),
    /// Something that can be asked for it.
    App(UsbDeviceInfo, Option<String>),
    /// Nothing yet: wait for the bootloader (near this position, if one is known).
    Wait(Option<String>),
}

fn enumerate(cli: &Cli, cmd: &str) -> Result<Vec<UsbDeviceInfo>, ExitCode> {
    ch32rv_usb::enumerate()
        .map_err(|e| fail(cli, cmd, ErrorKind::DeviceOpenFailed, e.to_string(), None))
}

fn only<'a>(
    cli: &Cli,
    cmd: &str,
    v: Vec<&'a UsbDeviceInfo>,
    what: &str,
) -> Result<Option<&'a UsbDeviceInfo>, ExitCode> {
    match v.len() {
        0 => Ok(None),
        1 => Ok(Some(v[0])),
        n => Err(crate::cmd_probe::fail_with_candidates(
            cli,
            cmd,
            ErrorKind::DeviceAmbiguous,
            format!("{n} {what} are connected"),
            Some("name one with --device ch32rv-iap://<bus>-<ports>"),
            v.iter()
                .map(|d| json!(format!("{IAP_SCHEME}{}", d.topology())))
                .collect(),
        )),
    }
}

/// en: Classify `dev` (named by `--device`): the bootloader, an application that can be asked
/// for it, or something else (refused). ja: `--device` のものを分ける。
fn classify(
    cli: &Cli,
    cmd: &str,
    dev: UsbDeviceInfo,
    port: Option<String>,
) -> Result<Found, ExitCode> {
    if is_iap(&dev) {
        return Ok(Found::Iap(dev));
    }
    if is_stock_app(&dev) || crate::cmd_isp::is_ch32rv_app(&dev) || port.is_some() {
        return Ok(Found::App(dev, port));
    }
    Err(fail(
        cli,
        cmd,
        ErrorKind::CapabilityUnsupported,
        format!(
            "{} at topology:{} is neither WeAct's IAP bootloader nor an application that can enter it",
            dev.usb_id(),
            dev.topology()
        ),
        Some(ENTRY_HINT),
    ))
}

fn resolve(cli: &Cli, cmd: &str, device: Option<&str>) -> Result<Found, ExitCode> {
    let devs = enumerate(cli, cmd)?;
    let iaps: Vec<&UsbDeviceInfo> = devs.iter().filter(|d| is_iap(d)).collect();
    let Some(sel) = device else {
        if let Some(d) = only(cli, cmd, iaps, "IAP bootloaders (1a86:fe17)")? {
            return Ok(Found::Iap(d.clone()));
        }
        let apps = devs.iter().filter(|d| is_stock_app(d)).collect();
        return Ok(
            match only(cli, cmd, apps, "WeAct applications (1a86:5537 / 5540)")? {
                Some(d) => Found::App(d.clone(), d.serial_ports().into_iter().next()),
                None => Found::Wait(None),
            },
        );
    };
    if let Some(r) = crate::cmd_isp::wait_for_boot(sel) {
        return match r {
            Ok(()) => Ok(Found::Wait(None)),
            Err(m) => Err(fail(cli, cmd, ErrorKind::Usage, m, None)),
        };
    }
    let at = sel
        .strip_prefix(IAP_SCHEME)
        .or_else(|| sel.strip_prefix("topology:"));
    if let Some(t) = at {
        if t.is_empty() {
            return Err(fail(
                cli,
                cmd,
                ErrorKind::Usage,
                format!("--device `{sel}` names no position"),
                None,
            ));
        }
        return match devs.iter().find(|d| d.topology() == t) {
            Some(d) => classify(cli, cmd, d.clone(), d.serial_ports().into_iter().next()),
            // en: Gone from there: the board may be in its bootloader already (the IAP comes up
            // on the USB 2 bus, a USBSS application on the USB 3 one), so wait near it.
            // ja: そこに居ない。もう IAP に居るかもしれない(IAP は USB 2、USBSS のアプリは USB 3)。
            None => Ok(Found::Wait(Some(t.to_owned()))),
        };
    }
    match crate::cmd_isp::find_usb_device(sel) {
        Ok(a) => classify(cli, cmd, a.dev, a.port),
        // en: The application port the IDE kept after the board went into its bootloader.
        // ja: 板が IAP に入った後も IDE に残るアプリの口。
        Err(m) if m.app_gone() => Ok(Found::Wait(None)),
        Err(m) => Err(m.fail(cli, cmd)),
    }
}

/// en: Ask `dev` for the bootloader, by what it is. ja: 相手に応じて IAP を頼む。
fn ask(cli: &Cli, cmd: &str, dev: &UsbDeviceInfo, port: Option<&str>) -> Result<(), ExitCode> {
    let at = dev.topology();
    let err = |kind, m: String| fail(cli, cmd, kind, m, Some(ENTRY_HINT));
    let said = match ((dev.vid(), dev.pid()), port) {
        (LA_APP_ID, _) => {
            let mut i = dev.open_interface(0, 0x01, 0x81).map_err(|e| {
                err(
                    ErrorKind::DeviceOpenFailed,
                    format!("opening the logic analyzer at topology:{at}: {e}"),
                )
            })?;
            let mut r = [0u8; 64];
            r[0] = LA_APP_ENTER_IAP;
            i.write(&r, Duration::from_secs(1)).map_err(|e| {
                err(
                    ErrorKind::TransferFailed,
                    format!("asking the logic analyzer for its IAP: {e}"),
                )
            })?;
            format!("asked WeAct's logic analyzer at topology:{at} for its IAP")
        }
        (DAP_APP_ID, Some(p)) => {
            serialport::new(p, DAP_APP_ENTRY_BAUD)
                .timeout(Duration::from_millis(100))
                .open()
                .map_err(|e| {
                    err(
                        ErrorKind::DeviceOpenFailed,
                        format!("opening {p} at {DAP_APP_ENTRY_BAUD} baud: {e}"),
                    )
                })?;
            format!("opened {p} at {DAP_APP_ENTRY_BAUD} baud (WeAct's USB-UART + DAP: its IAP)")
        }
        (_, Some(p)) => {
            crate::cmd_isp::touch1200(p).map_err(|e| {
                err(
                    ErrorKind::DeviceOpenFailed,
                    format!("1200 bps touch on {p}: {e}"),
                )
            })?;
            format!("1200 bps touch on {p} (topology:{at})")
        }
        (_, None) => {
            let Some(intf) = dev.dfu_runtime_interface() else {
                return Err(err(
                    ErrorKind::CapabilityUnsupported,
                    format!(
                        "the device at topology:{at} has no serial port and no DFU run-time interface to ask"
                    ),
                ));
            };
            return crate::cmd_boot::send_detach(cli, dev, intf)
                .map(|_| ())
                .map_err(|e| err(ErrorKind::DeviceOpenFailed, e));
        }
    };
    if !cli.json {
        eprintln!("{said}");
    }
    Ok(())
}

/// en: Wait for the bootloader: at `near` first; any one bootloader after a second (it comes up
/// on another bus than a USBSS application), but none of `before`, the positions of the
/// bootloaders that were there before ours was asked for.
/// ja: IAP を待つ。まず同じ位置、1 秒後からは唯一の 1 台(USBSS のアプリとは別の bus に出るため)。
/// `before`(頼む前から居た IAP の位置)は選ばない。
fn wait_iap(
    cli: &Cli,
    cmd: &str,
    near: Option<&str>,
    before: &[String],
    wait: Duration,
    hint: bool,
) -> Result<UsbDeviceInfo, ExitCode> {
    let start = Instant::now();
    let deadline = start + wait;
    if hint && !cli.json {
        eprintln!(
            "waiting up to {} s for WeAct's IAP bootloader (1a86:fe17): {ENTRY_HINT}",
            wait.as_secs()
        );
    }
    let mut countdown = crate::cmd_isp::Countdown::new(deadline);
    loop {
        let devs = ch32rv_usb::enumerate().unwrap_or_default();
        let iaps: Vec<&UsbDeviceInfo> = devs
            .iter()
            .filter(|d| is_iap(d) && !before.contains(&d.topology()))
            .collect();
        if let Some(d) = near.and_then(|t| iaps.iter().find(|d| d.topology() == t)) {
            return Ok((*d).clone());
        }
        if (near.is_none() || start.elapsed() > Duration::from_secs(1)) && iaps.len() == 1 {
            return Ok(iaps[0].clone());
        }
        if iaps.len() > 1 && near.is_none() {
            // Two or more: refused, naming them.
            only(cli, cmd, iaps, "IAP bootloaders (1a86:fe17)")?;
        }
        if Instant::now() > deadline {
            return Err(fail(
                cli,
                cmd,
                ErrorKind::DeviceNotFound,
                format!(
                    "WeAct's IAP bootloader (1a86:fe17) did not come up within {} s",
                    wait.as_secs()
                ),
                Some(ENTRY_HINT),
            ));
        }
        if hint && !cli.json {
            countdown.tick();
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// en: The bootloader `--device` leads to, entered if need be, opened. ja: IAP を開く(要れば入れて)。
fn reach(
    cli: &Cli,
    cmd: &str,
    device: Option<&str>,
    wait: u64,
) -> Result<Box<dyn weact_iap::Link>, ExitCode> {
    let wait = Duration::from_secs(wait);
    let dev = match resolve(cli, cmd, device)? {
        Found::Iap(d) => d,
        Found::App(d, port) => {
            let before: Vec<String> = ch32rv_usb::enumerate()
                .unwrap_or_default()
                .iter()
                .filter(|d| is_iap(d))
                .map(UsbDeviceInfo::topology)
                .collect();
            ask(cli, cmd, &d, port.as_deref())?;
            wait_iap(
                cli,
                cmd,
                Some(&d.topology()),
                &before,
                wait.max(Duration::from_secs(15)),
                false,
            )?
        }
        Found::Wait(near) => wait_iap(cli, cmd, near.as_deref(), &[], wait, true)?,
    };
    if !cli.json {
        eprintln!("IAP bootloader at topology:{}", dev.topology());
    }
    // en: A device that just came up is not ours at once (udev grants the node a moment later).
    // ja: 出たばかりの device はすぐには開けない(udev の権限付けが遅れる)。
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match weact_iap::open(&dev) {
            Ok(l) => return Ok(l),
            Err(IapError::Usb(
                ch32rv_usb::UsbError::AccessDenied(_) | ch32rv_usb::UsbError::Busy(_),
            )) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(250));
            }
            Err(e) => {
                return Err(fail(
                    cli,
                    cmd,
                    ErrorKind::DeviceOpenFailed,
                    format!(
                        "opening the IAP bootloader at topology:{}: {e}",
                        dev.topology()
                    ),
                    Some(if cfg!(target_os = "linux") {
                        "check permissions for the device: the udev rule for 1a86:fe17 (`ch32rv doctor --emit-udev`)"
                    } else {
                        "is another program (WeAct's upgrade tool) using it?"
                    }),
                ));
            }
        }
    }
}

fn iap_fail(cli: &Cli, cmd: &str, e: IapError) -> ExitCode {
    let kind = match e {
        IapError::Refused { .. } => ErrorKind::TransferFailed,
        IapError::NoAnswer(_) => ErrorKind::TransportTimeout,
        _ => ErrorKind::TransferFailed,
    };
    fail(
        cli,
        cmd,
        kind,
        e.to_string(),
        Some("the slot may be left erased or partly written: write it again"),
    )
}

/// en: The slot an image goes to and the bytes from its base: an ELF / HEX starts at a slot's
/// base (`--slot`, if given, must agree); a bin needs `--slot`. Nothing outside that slot.
/// ja: 像の行くスロットと、基底からの byte。ELF / HEX は先頭番地がスロットの基底(`--slot` が
/// あれば一致)。bin は `--slot` が要る。スロットの外は断る。
pub(crate) fn slot_image(
    image: &ch32rv_flash::Image,
    slot: Option<u8>,
) -> Result<(u8, Vec<u8>), (String, &'static str)> {
    let start = image
        .segments
        .iter()
        .map(|s| s.addr)
        .min()
        .ok_or(("the image is empty".to_owned(), ""))?;
    let end = image
        .segments
        .iter()
        .map(|s| s.addr as u64 + s.data.len() as u64)
        .max()
        .unwrap_or(start as u64);
    let bases = "0x08006000 (slot 0), 0x08052000 (slot 1), 0x0809E000 (slot 2)";
    let s = match weact_iap::slot_of_base(start) {
        Some(s) => s,
        None if start < SLOT_BASES[0] => {
            return Err((
                format!(
                    "the image starts at 0x{start:08x}, inside the IAP bootloader (0x08000000..0x08005FFF)"
                ),
                "build it for an App Start of a slot (0x08006000 / 0x08052000 / 0x0809E000); an image for 0x08000000 replaces the IAP and is written with a debug probe",
            ));
        }
        None => {
            return Err((
                format!("the image starts at 0x{start:08x}, not at a slot's base ({bases})"),
                "build it for the slot's App Start",
            ));
        }
    };
    if let Some(want) = slot
        && want != s
    {
        return Err((
            format!("the image is linked for slot {s} (0x{start:08x}), not slot {want}"),
            "drop --slot, or build it for that slot's App Start",
        ));
    }
    let base = SLOT_BASES[usize::from(s)];
    let limit = base as u64 + SLOT_SIZE as u64;
    if end > limit {
        return Err((
            format!(
                "the image ends at 0x{end:08x}, past slot {s} (0x{base:08x}..0x{:08x}, 304 KiB)",
                limit - 1
            ),
            "it must fit in one slot; the next slot and the IAP's settings (0x080EA000..) are left alone",
        ));
    }
    let mut flat = vec![0xffu8; (end - base as u64) as usize];
    for seg in &image.segments {
        let o = (seg.addr - base) as usize;
        flat[o..o + seg.data.len()].copy_from_slice(&seg.data);
    }
    Ok((s, flat))
}

fn check_slot(cli: &Cli, cmd: &str, slot: Option<u8>) -> Result<(), ExitCode> {
    match slot {
        Some(s) if usize::from(s) >= SLOT_BASES.len() => Err(fail(
            cli,
            cmd,
            ErrorKind::Usage,
            format!("--slot {s}: the IAP has slots 0, 1 and 2"),
            None,
        )),
        _ => Ok(()),
    }
}

/// `boot iap flash`: write `file` into a slot and (with `activate`) make it the boot slot.
#[allow(clippy::too_many_arguments)]
pub fn iap_flash(
    cli: &Cli,
    cmd: &'static str,
    file: &std::path::Path,
    format: ch32rv_contract::policy::ImageFormat,
    slot: Option<u8>,
    device: Option<&str>,
    wait: u64,
    erase: EraseMode,
    activate: bool,
) -> ExitCode {
    if let Some(c) = crate::cmd_boot::refuse_erase(cli, cmd, "WeAct's IAP", erase) {
        return c;
    }
    if let Err(c) = check_slot(cli, cmd, slot) {
        return c;
    }
    let bytes = match std::fs::read(file) {
        Ok(b) => b,
        Err(e) => {
            return fail(
                cli,
                cmd,
                ErrorKind::Usage,
                format!("cannot read {}: {e}", file.display()),
                None,
            );
        }
    };
    if crate::cmd_flash::carries_no_address(&bytes, format, file) && slot.is_none() {
        return fail(
            cli,
            cmd,
            ErrorKind::Usage,
            "a bin carries no address: name its slot with --slot 0|1|2".to_owned(),
            None,
        );
    }
    let at = slot.map(|s| SLOT_BASES[usize::from(s)]);
    let image = match crate::cmd_flash::parse_image(
        &bytes,
        format,
        file,
        at,
        ch32rv_flash::CODE_FLASH_START,
    ) {
        Ok(i) => i,
        Err(e) => return fail(cli, cmd, ErrorKind::Usage, e.to_string(), None),
    };
    let (slot, flat) = match slot_image(&image, slot) {
        Ok(x) => x,
        Err((m, hint)) => {
            return fail(
                cli,
                cmd,
                ErrorKind::Usage,
                m,
                (!hint.is_empty()).then_some(hint),
            );
        }
    };
    let base = SLOT_BASES[usize::from(slot)];
    if cli.dry_run {
        println!(
            "would write {} byte(s) ({} padded to 8 KiB) into slot {slot} (0x{base:08x}) through WeAct's IAP{}",
            flat.len(),
            weact_iap::pad(&flat).len(),
            if activate {
                " and make it the boot slot"
            } else {
                ""
            }
        );
        return ExitCode::SUCCESS;
    }
    let mut link = match reach(cli, cmd, device, wait) {
        Ok(l) => l,
        Err(c) => return c,
    };
    let say = !cli.json;
    if say {
        eprintln!(
            "writing {} bytes into slot {slot} (0x{base:08x}) ...",
            flat.len()
        );
    }
    let started = Instant::now();
    let mut last = None;
    let written = match weact_iap::write_slot(
        link.as_mut(),
        slot,
        &flat,
        activate,
        &mut |p, done, total| {
            let q = if p == Phase::Erase {
                0
            } else {
                done * 4 / total.max(1)
            };
            if say && last != Some((p, q)) {
                last = Some((p, q));
                match p {
                    Phase::Erase => eprintln!("  erasing slot {slot}"),
                    Phase::Program if q > 0 => eprintln!("  written {}%", q * 25),
                    Phase::Verify if q > 0 => eprintln!("  verified {}%", q * 25),
                    _ => {}
                }
            }
        },
    ) {
        Ok(w) => w,
        Err(e) => return iap_fail(cli, cmd, e),
    };
    let secs = started.elapsed().as_secs_f64();
    if cli.json {
        let mut env = ResultEnvelope::success(cmd);
        env.result = Some(json!({
            "flash": {
                "bytes": written.bytes,
                "programmer": "weact-iap",
                "family": "CH32H417",
                "usb": "1a86:fe17",
                "slot": slot,
                "address": format!("0x{base:08x}"),
                "activated": activate,
                // The IAP erases the slot it is told to write.
                "scope": "slot",
                "skipped": false,
                "verified": true,
                // With activate the chip resets into the slot on its own; without it, it stays in
                // the bootloader.
                "running": if activate { Value::Null } else { json!(false) },
                "seconds": secs,
            }
        }));
        crate::print_envelope(&env)
    } else {
        println!(
            "wrote {} bytes into slot {slot} (0x{base:08x}) in {secs:.2} s, verified; {}",
            written.bytes,
            if activate {
                "it is the boot slot now and starts"
            } else {
                "the board stays in its IAP bootloader (`boot iap select --slot N` or `boot iap reboot` leaves it)"
            }
        );
        ExitCode::SUCCESS
    }
}

/// `boot iap select`: make `slot` the boot slot and run it.
pub fn iap_select(cli: &Cli, slot: u8, device: Option<&str>, wait: u64) -> ExitCode {
    const CMD: &str = "boot.iap.select";
    if let Err(c) = check_slot(cli, CMD, Some(slot)) {
        return c;
    }
    let mut link = match reach(cli, CMD, device, wait) {
        Ok(l) => l,
        Err(c) => return c,
    };
    if let Err(e) = weact_iap::select(link.as_mut(), slot) {
        return fail(
            cli,
            CMD,
            ErrorKind::TransferFailed,
            e.to_string(),
            Some("an empty slot is refused"),
        );
    }
    done(
        cli,
        CMD,
        json!({"slot": slot, "address": format!("0x{:08x}", SLOT_BASES[usize::from(slot)])}),
        &format!("slot {slot} is the boot slot now and starts"),
    )
}

/// `boot iap reboot`: leave the bootloader into the boot slot.
pub fn iap_reboot(cli: &Cli, device: Option<&str>, wait: u64) -> ExitCode {
    const CMD: &str = "boot.iap.reboot";
    let mut link = match reach(cli, CMD, device, wait) {
        Ok(l) => l,
        Err(c) => return c,
    };
    if let Err(e) = weact_iap::reboot(link.as_mut()) {
        return fail(cli, CMD, ErrorKind::TransferFailed, e.to_string(), None);
    }
    done(cli, CMD, json!({}), "rebooted into the boot slot")
}

fn done(cli: &Cli, cmd: &'static str, result: Value, line: &str) -> ExitCode {
    if cli.json {
        let mut env = ResultEnvelope::success(cmd);
        env.result = Some(result);
        crate::print_envelope(&env)
    } else {
        println!("{line}");
        ExitCode::SUCCESS
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use ch32rv_flash::{Image, Segment};

    fn img(segs: &[(u32, usize)]) -> Image {
        Image {
            segments: segs
                .iter()
                .map(|&(addr, n)| Segment {
                    addr,
                    data: vec![0x5a; n],
                })
                .collect(),
        }
    }

    #[test]
    fn slot_from_the_image() {
        let (s, flat) = slot_image(&img(&[(0x0809_e000, 16), (0x0809_e100, 4)]), None).unwrap();
        assert_eq!(s, 2);
        assert_eq!(flat.len(), 0x104);
        assert_eq!(flat[0x20], 0xff);
        assert_eq!(slot_image(&img(&[(0x0805_2000, 4)]), Some(1)).unwrap().0, 1);
    }

    #[test]
    fn refusals() {
        // The IAP itself, the wrong slot, not a base, across the end of a slot.
        assert!(
            slot_image(&img(&[(0x0800_0000, 4)]), None)
                .unwrap_err()
                .0
                .contains("IAP")
        );
        assert!(
            slot_image(&img(&[(0x0805_2000, 4)]), Some(2))
                .unwrap_err()
                .0
                .contains("slot 1")
        );
        assert!(slot_image(&img(&[(0x0805_3000, 4)]), None).is_err());
        assert!(
            slot_image(&img(&[(0x0809_e000, SLOT_SIZE as usize + 1)]), None)
                .unwrap_err()
                .0
                .contains("past slot 2")
        );
        assert!(slot_image(&img(&[(0x0809_e000, SLOT_SIZE as usize)]), None).is_ok());
    }
}
