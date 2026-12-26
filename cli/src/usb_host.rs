//! en: Whether the target's own USB is connected to a host right now, for `flash --before auto`:
//! a reset there is seen by the host (and, on some boards and hubs, costs the board its power),
//! so such a target is written halted where it runs instead.
//!
//! Measured on the bench (2026-12-09):
//! - a USB peripheral (CH32X035 USBFS, enumerated): halted in place for 15 s, the host saw
//!   nothing (the SIE answers NAK by itself); the registers say it is enumerated (D+/D- pull-up
//!   on, a device address set).
//! - software USB (rv003usb on CH32V003 / V006): halted in place, the host reset the device after
//!   1.5 s, gave it up at 4.5 s and cycled the hub port's power at 5.5 s. A reset-halt dropped a
//!   GPIO-driven pull-up (WeAct V006: a clean unplug), but on a board with a fixed pull-up
//!   (UIAPduino) the host tried to enumerate the halted chip and the hub cut the port's power in
//!   about 1 s. Holding D- low (SE0) after halting in place made the host see a plain unplug on
//!   both, and nothing more for 20 s. The software USB is found by its EXTI: a falling-edge
//!   interrupt on a pin that sees an edge every millisecond (the host's keep-alive).
//!
//! ja: target 自身の USB が今ホストにつながっているか(`flash --before auto`)。つながっていれば
//! reset はホストに見え(板とハブによっては電源も切られる)、その場で止めて書く。
//! 計測(2026-12-09): USB の周辺(X035 の USBFS、列挙済み)は 15 s 止めてもホストは無反応(SIE が
//! 自分で NAK を返す)。レジスタで列挙済み(プルアップ有効、アドレスあり)と分かる。ソフト USB
//! (rv003usb、V003 / V006)は、その場で止めると 1.5 s でホストが reset、4.5 s で諦め、5.5 s でハブの
//! 口の電源を切り直した。reset-halt は GPIO のプルアップなら素直な抜去(WeAct の V006)だが、
//! 固定のプルアップ(UIAPduino)ではホストが止まった石を列挙しようとして約 1 s で電源を切った。
//! その場で止めて D- を low(SE0)に保つと、どちらもホストは抜去とだけ見て、20 s 何も起きなかった。
//! ソフト USB は EXTI で見つける: 立ち下がりの割り込みがあり、1 ms ごとに縁が来る(ホストの
//! keep-alive)ピン。

use ch32rv_dmi::TargetAccess;
use std::time::Duration;

/// en: What showed the target's USB to be in use by a host.
/// ja: target の USB がホストに使われていると分かった手掛かり。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UsbHost {
    /// A USB peripheral a host has enumerated (its name).
    Peripheral(&'static str),
    /// Software USB whose D- is this pin (port index: 0 = A, 1 = B, 2 = C, 3 = D).
    SoftUsb { port: u8, pin: u8 },
}

impl std::fmt::Display for UsbHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UsbHost::Peripheral(name) => write!(f, "{name} enumerated by a host"),
            UsbHost::SoftUsb { port, pin } => write!(
                f,
                "software USB with a host's keep-alive on P{}{pin}",
                char::from(b'A' + port)
            ),
        }
    }
}

/// en: A USB device controller and how to read whether a host has enumerated it.
/// ja: USB の device controller と、ホストに列挙されたかの読み方。
#[derive(Debug, Clone, Copy)]
enum Controller {
    /// WCH's SIE (USBFS / OTG_FS / USBHD / USBHS): control byte at +0 (bit 7 host mode, this
    /// pull-up bit), device address at +3.
    Sie {
        name: &'static str,
        base: u32,
        pull_up: u8,
        /// Its clock enable in RCC_AHBPCENR.
        clock: u32,
    },
    /// The ST-style USBD (fsdev) of the CH32V20x: DADDR at +0x4C (bit 7 EF, the address below).
    Fsdev { name: &'static str, base: u32 },
}

/// en: The device controllers of a family (EVT headers: `USBFS_BASE`, `USBHS_BASE`, USBD at
/// APB1 + 0x5C00). The families not listed are not checked (a reset-halt, as before).
/// ja: family の device controller(EVT のヘッダ)。無い family は調べない(今までどおり reset-halt)。
fn controllers(family: &str) -> &'static [Controller] {
    const fn sie(name: &'static str, base: u32, pull_up: u8, clock: u32) -> Controller {
        Controller::Sie {
            name,
            base,
            pull_up,
            clock,
        }
    }
    const FS_OTG: Controller = sie("USBFS", 0x5000_0000, 0x20, 1 << 12);
    let f = family.to_ascii_uppercase();
    if f.starts_with("CH32V10") {
        &[const { sie("USBHD", 0x4002_3400, 0x20, 1 << 12) }]
    } else if f.starts_with("CH32V20X") {
        &[
            FS_OTG,
            Controller::Fsdev {
                name: "USBD",
                base: 0x4000_5C00,
            },
        ]
    } else if f.starts_with("CH32V30") {
        &[FS_OTG, const { sie("USBHS", 0x4002_3400, 0x10, 1 << 11) }]
    } else if f.starts_with("CH32L103") {
        &[FS_OTG]
    } else if f.starts_with("CH32X035") {
        &[const { sie("USBFS", 0x4002_3400, 0x20, 1 << 12) }]
    } else if f.starts_with("CH32M030") {
        // Bit 3 there (EVT `RCC_HBPeriph_USBFS`), bit 12 on the others.
        &[const { sie("USBFS", 0x4002_3400, 0x20, 1 << 3) }]
    } else {
        &[]
    }
}

/// RCC_AHBPCENR and RCC_APB1PCENR of the families in [`controllers`] (EVT `RCC_TypeDef`).
const RCC_AHBPCENR: u32 = 0x4002_1014;
const RCC_APB1PCENR: u32 = 0x4002_101C;
/// The USBD's clock enable in RCC_APB1PCENR.
const APB1_USBD: u32 = 1 << 23;

/// en: The families with no USB peripheral, where a board's USB is software USB (rv003usb).
/// ja: USB の周辺が無い family(板の USB はソフト USB)。
fn has_software_usb_only(family: &str) -> bool {
    let f = family.to_ascii_uppercase();
    f == "CH32V003" || f == "CH32V006"
}

const AFIO_EXTICR: u32 = 0x4001_0008;
const EXTI_BASE: u32 = 0x4001_0400;
const EXTI_INTFR: u32 = EXTI_BASE + 0x14;
/// GPIOA..GPIOD on the CH32V003 / V006 (EVT `GPIOx_BASE`).
const GPIO_BASE: [u32; 4] = [0x4001_0800, 0x4001_0C00, 0x4001_1000, 0x4001_1400];
/// A low-speed host's keep-alive comes every 1 ms: three of them.
const KEEP_ALIVE_WAIT: Duration = Duration::from_millis(3);

fn word<T: TargetAccess>(t: &mut T, addr: u32) -> Option<u32> {
    t.read_words(addr, 1).ok()?.first().copied()
}

/// en: Look for a host on the target's USB. The hart must be halted. Reads only, but for the
/// EXTI pending flags of the lines it checks (cleared to see whether an edge comes again).
/// ja: target の USB にホストがいるか。hart は止まっていること。読むだけ(調べる EXTI の
/// 保留フラグだけは、縁がまた来るかを見るために消す)。
pub(crate) fn detect<T: TargetAccess>(t: &mut T, family: &str) -> Option<UsbHost> {
    for c in controllers(family) {
        // en: A peripheral whose clock is off is in use by nobody, and its registers read as what
        // the bus last carried: a CH32V203's USBFS read `37 00 09 0a`, a pull-up and an address,
        // under a sketch with no USB (2026-12-26). ja: クロックの切れた周辺は使われていない。読むと
        // バスの残り値が返り、USB を使わない sketch の V203 で「プルアップあり、アドレスあり」に見えた。
        let (enable, clock) = match *c {
            Controller::Sie { clock, .. } => (RCC_AHBPCENR, clock),
            Controller::Fsdev { .. } => (RCC_APB1PCENR, APB1_USBD),
        };
        if word(t, enable).is_none_or(|v| v & clock == 0) {
            continue;
        }
        match *c {
            Controller::Sie {
                name,
                base,
                pull_up,
                ..
            } => {
                let Some(v) = word(t, base) else { continue };
                let ctrl = v as u8;
                let addr = (v >> 24) as u8 & 0x7F;
                if ctrl & 0x80 == 0 && ctrl & pull_up != 0 && addr != 0 {
                    return Some(UsbHost::Peripheral(name));
                }
            }
            Controller::Fsdev { name, base } => {
                let Some(v) = word(t, base + 0x4C) else {
                    continue;
                };
                if v & 0x80 != 0 && v & 0x7F != 0 {
                    return Some(UsbHost::Peripheral(name));
                }
            }
        }
    }
    if has_software_usb_only(family) {
        return software_usb(t);
    }
    None
}

/// en: rv003usb takes a falling-edge EXTI interrupt on a USB line; a host that is there sends
/// keep-alives (an EOP: D- falls) every millisecond. The line also has to idle high (D- of a
/// low-speed device), which is the pin held low later.
/// ja: rv003usb は USB の線に立ち下がりの EXTI 割り込みを取る。ホストがいれば 1 ms ごとに
/// keep-alive(EOP で D- が落ちる)。普段 high の線(low speed の D-)であること。後で low に保つピン。
fn software_usb<T: TargetAccess>(t: &mut T) -> Option<UsbHost> {
    let exti = t.read_words(EXTI_BASE, 4).ok()?;
    let (intenr, ftenr) = (exti[0], exti[3]);
    let exticr = word(t, AFIO_EXTICR)?;
    for line in 0..8u8 {
        let bit = 1u32 << line;
        if intenr & ftenr & bit == 0 {
            continue;
        }
        let port = ((exticr >> (2 * line)) & 3) as u8;
        // Two windows in a row, so that one stray edge (a button) is not taken for a host.
        let mut edges = 0;
        for _ in 0..2 {
            t.write_words(EXTI_INTFR, &[bit]).ok()?;
            std::thread::sleep(KEEP_ALIVE_WAIT);
            if word(t, EXTI_INTFR)? & bit != 0 {
                edges += 1;
            }
        }
        let idr = word(t, GPIO_BASE[usize::from(port)] + 0x08)?;
        if edges == 2 && idr & bit != 0 {
            return Some(UsbHost::SoftUsb { port, pin: line });
        }
    }
    None
}

/// en: A software-USB D- held low, and what its pin was before.
/// ja: low に保った D- と、そのピンの元の設定。
#[derive(Debug, Clone, Copy)]
pub(crate) struct HeldLow {
    gpio: u32,
    cfglr: u32,
    outdr: u32,
}

/// en: Hold the software USB's D- low (SE0 with D+, which idles low): the host sees an unplug
/// and stops talking to the halted chip, so it neither resets it nor cycles the port's power.
/// The reset after writing gives the pin back to the program; [`release`] does it without one.
/// ja: ソフト USB の D- を low に保つ(普段 low の D+ と合わせて SE0)。ホストは抜去と見て、止まった
/// 石に話しかけない(reset も電源の切り直しもしない)。書いた後の reset でピンはプログラムに戻る。
/// reset しないときは [`release`]。
pub(crate) fn hold_d_minus_low<T: TargetAccess>(t: &mut T, host: UsbHost) -> Option<HeldLow> {
    let UsbHost::SoftUsb { port, pin } = host else {
        return None;
    };
    let gpio = GPIO_BASE[usize::from(port)];
    let cfglr = word(t, gpio)?;
    let outdr = word(t, gpio + 0x0C)?;
    // BCR first, so the pin never drives high; then output push-pull 10 MHz (MODE 01, CNF 00).
    t.write_words(gpio + 0x14, &[1 << pin]).ok()?;
    let shift = 4 * u32::from(pin);
    t.write_words(gpio, &[(cfglr & !(0xF << shift)) | (0x1 << shift)])
        .ok()?;
    Some(HeldLow { gpio, cfglr, outdr })
}

/// en: Give the held pin back as it was (for a write that ends without a reset).
/// ja: 保ったピンを元に戻す(reset で終わらない書き込み用)。
pub(crate) fn release<T: TargetAccess>(t: &mut T, held: HeldLow) {
    let _ = t.write_words(held.gpio + 0x0C, &[held.outdr]);
    let _ = t.write_words(held.gpio, &[held.cfglr]);
}

/// en: How `flash` stops the target, decided: the `--before` asked for, made concrete.
/// ja: `flash` の止め方の決定(`--before` を具体にしたもの)。
#[derive(Debug, Clone, Copy)]
pub(crate) struct Stop {
    /// `ResetHalt` or `Halt`, never `Auto`.
    pub mode: crate::args::BeforeMode,
    pub host: Option<UsbHost>,
    pub held: Option<HeldLow>,
    /// The target was halted and read here (the WCH stub wants a fresh attach after that).
    pub touched: bool,
}

/// en: Decide `--before`: `auto` halts the target where it runs and writes it there when its USB
/// is in use by a host, else reset-halts it as before. `halt` and `auto` hold a software USB's
/// D- low while it is halted. `reset-halt` reads nothing. A replay (recorded before this step)
/// reads nothing either: `auto` is then a reset-halt.
/// ja: `--before` を決める。`auto` は USB がホストに使われていればその場で止めて書き、無ければ
/// 今までどおり reset-halt。`halt` と `auto` は止まっている間ソフト USB の D- を low に保つ。
/// `reset-halt` は何も読まない。再生(この手順より前の録音)も読まない(`auto` は reset-halt)。
pub(crate) fn decide<T: TargetAccess>(
    t: &mut T,
    family: &str,
    before: crate::args::BeforeMode,
) -> Stop {
    use crate::args::BeforeMode as B;
    let plain = |mode| Stop {
        mode,
        host: None,
        held: None,
        touched: false,
    };
    let fallback = if before == B::Auto {
        B::ResetHalt
    } else {
        before
    };
    if before == B::ResetHalt || ch32rv_usb::replay::active() || t.halt().is_err() {
        return plain(fallback);
    }
    let host = detect(t, family);
    let mode = match (before, host) {
        (B::Auto, Some(_)) | (B::Halt, _) => B::Halt,
        _ => B::ResetHalt,
    };
    let held = host
        .filter(|_| mode == B::Halt)
        .and_then(|h| hold_d_minus_low(t, h));
    Stop {
        mode,
        host,
        held,
        touched: true,
    }
}

/// en: The `-v` note on what `--before` came to.
/// ja: `--before` の決定の `-v` の注記。
pub(crate) fn note(cli: &crate::args::Cli, asked: crate::args::BeforeMode, stop: &Stop) {
    if cli.verbose == 0 || cli.json {
        return;
    }
    let mode = match stop.mode {
        crate::args::BeforeMode::Halt => "halt where it runs",
        _ => "reset-halt",
    };
    match (asked, stop.host) {
        (_, Some(h)) => eprintln!(
            "note: before writing: {mode} ({h}{})",
            if stop.held.is_some() {
                "; D- held low while halted"
            } else {
                ""
            }
        ),
        (crate::args::BeforeMode::Auto, None) => {
            eprintln!("note: before writing: {mode} (no host on the target's USB)")
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd_target::mmio_fake::Mmio;

    #[test]
    fn a_usb_peripheral_without_its_clock_is_not_in_use() {
        // (family, clock register, clock bit, the word read, its value for an enumerated device)
        for (family, rcc, clock, at, v) in [
            ("CH32V20x", 0x4002_1014, 12, 0x5000_0000, 0x0A09_0037),
            ("CH32V20x", 0x4002_101C, 23, 0x4000_5C4C, 0x0000_0085),
            ("CH32V307", 0x4002_1014, 12, 0x5000_0000, 0x0500_0020),
            ("CH32V307", 0x4002_1014, 11, 0x4002_3400, 0x0500_0010),
            ("CH32V103", 0x4002_1014, 12, 0x4002_3400, 0x0500_0020),
            ("CH32L103", 0x4002_1014, 12, 0x5000_0000, 0x0500_0020),
            ("CH32X035", 0x4002_1014, 12, 0x4002_3400, 0x0500_0020),
            ("CH32M030", 0x4002_1014, 3, 0x4002_3400, 0x0500_0020),
        ] {
            let mut t = Mmio::new(&[(at, v), (rcc, !(1u32 << clock))]);
            assert_eq!(detect(&mut t, family), None, "{family} {at:#x}");
            let mut t = Mmio::new(&[(at, v), (rcc, 1 << clock)]);
            assert!(
                matches!(detect(&mut t, family), Some(UsbHost::Peripheral(_))),
                "{family} {at:#x}"
            );
        }
    }

    #[test]
    fn families_name_their_usb_controllers() {
        assert!(controllers("CH32V003").is_empty());
        assert!(has_software_usb_only("CH32V006"));
        assert!(!has_software_usb_only("CH32X035"));
        assert_eq!(controllers("CH32V20x").len(), 2);
        assert_eq!(controllers("CH32V307").len(), 2);
        assert_eq!(controllers("CH32X035").len(), 1);
        assert!(controllers("CH32H417").is_empty());
    }

    #[test]
    fn a_host_is_named_for_the_note() {
        assert_eq!(
            UsbHost::SoftUsb { port: 3, pin: 4 }.to_string(),
            "software USB with a host's keep-alive on PD4"
        );
        assert_eq!(
            UsbHost::Peripheral("USBFS").to_string(),
            "USBFS enumerated by a host"
        );
    }
}
