//! `boot hid flash`: rv003usb/UIAPduino HID scratchpad bootloader.

use std::process::ExitCode;
use std::time::{Duration, Instant};

use ch32rv_boot::{HidBoot, HidBootError};
use ch32rv_contract::{ErrorKind, ResultEnvelope};

use ch32rv_contract::policy::EraseMode;

use crate::args::Cli;
use crate::cmd_probe::fail;

/// en: `--erase` on a bootloader that erases the pages / blocks it writes and keeps the rest:
/// sector and keep-store say what it does; chip (it has no whole-flash erase) and none (it always
/// erases what it writes) are refused, exit 24, before any device is opened.
/// ja: 書く page / block を自分で消し、残りを保つ bootloader。chip と none は断る(exit 24)。
pub(crate) fn refuse_erase(cli: &Cli, cmd: &str, path: &str, erase: EraseMode) -> Option<ExitCode> {
    matches!(erase, EraseMode::Chip | EraseMode::None).then(|| {
        fail(
            cli,
            cmd,
            ErrorKind::CapabilityUnsupported,
            format!("{path} cannot honour --erase {}", erase.as_str()),
            Some("it erases only what it writes: leave --erase out (the IDE's Erase All Flash: Disabled), or use --erase sector or keep-store"),
        )
    })
}

/// en: The `store` object of a writer that never touches flash outside the image.
/// ja: image の外に触れない経路の `store`。
pub(crate) fn store_untouched(store: Option<ch32rv_flash::StoreRegion>) -> serde_json::Value {
    crate::cmd_flash::store_json(store, "untouched")
}

/// en: `cmd` is the command the user ran (`boot.hid.flash`, or `isp.flash` / `flash` routed
/// here): the envelope names it, the route is `result.flash.programmer` ("hid").
/// ja: `cmd` は利用者が実行したコマンド(経路ではない。経路は programmer)。
pub fn hid_flash(
    cli: &Cli,
    cmd: &'static str,
    file: &std::path::Path,
    usb_id: Option<&str>,
    wait_secs: u64,
    device: Option<&str>,
    erase: EraseMode,
) -> ExitCode {
    // en: `--unprotect` is taken on every write route but not passed here: the HID bootloader
    // cannot turn read protection off, so a protected chip is refused with the way that can (see
    // `hid_error`). ja: `--unprotect` はどの経路でも受けるがここには渡さない(HID は保護を外せない)。
    if let Some(c) = refuse_erase(cli, cmd, "the HID bootloader", erase) {
        return c;
    }
    let id = match usb_id.map(parse_usb_id).transpose() {
        Ok(id) => id,
        Err(message) => {
            return fail(
                cli,
                cmd,
                ErrorKind::Usage,
                message,
                Some("use VID:PID, e.g. 1209:b803"),
            );
        }
    };
    // en: bin, Intel HEX or ELF, as the help says (before, every file was taken as a bin: an
    // ELF or a .hex came out as "too large" or, if small enough, written as it was).
    // ja: bin・Intel HEX・ELF(以前はどれも bin として読み、ELF や .hex をそのまま扱っていた)。
    let image = match crate::cmd_isp::load_image(cli, cmd, file) {
        Ok(i) => i,
        Err(code) => return code,
    };
    if cli.dry_run {
        println!(
            "would flash {} byte(s) through HID {}",
            image.len(),
            usb_id.unwrap_or("1209:b803 or 1209:b003")
        );
        return ExitCode::SUCCESS;
    }

    // en: `--device topology:<bus>-<ports>`, or the IDE's `ch32rv-hid://<topology>`, picks one
    // bootloader by position; without it the first one found is used.
    // ja: `--device topology:<位置>` か IDE の `ch32rv-hid://<topology>` で位置の bootloader を選ぶ。
    // 無ければ最初の 1 台。
    // The IDE's waiting port: no position, the user enters the bootloader after pressing Upload.
    let waiting = match device.and_then(crate::cmd_isp::wait_for_boot) {
        Some(Err(m)) => return fail(cli, cmd, ErrorKind::Usage, m, None),
        Some(Ok(())) => true,
        None => false,
    };
    let topology = match device {
        Some(d) if !waiting => match hid_position(d) {
            Ok(t) => Some(t.to_owned()),
            Err((m, hint)) => return fail(cli, cmd, ErrorKind::Usage, m, Some(&hint)),
        },
        _ => None,
    };
    let mut wait = Duration::from_secs(wait_secs);
    if waiting {
        wait = wait.max(crate::cmd_isp::BOOT_WAIT);
    }
    let boot = match open_waiting(id, topology.as_deref(), wait) {
        Ok(boot) => boot,
        Err(e) => return hid_error(cli, cmd, e),
    };
    if let Some(name) = cli.chip.as_deref() {
        boot.assume_chip(name);
    }
    // --chip or the image names another chip: nothing written, the application is started again.
    if let Some(id) = boot.chip_id() {
        let db = ch32rv_target::Db::builtin();
        let refused = match cli.chip.as_deref().map(|c| crate::oep::chip_agrees(c, id)) {
            Some(Err(m)) => Some((m, "pass the correct --chip, or omit it")),
            _ => crate::session::check_image_chip(&db, id)
                .err()
                .map(|m| (m, crate::session::IMAGE_CHIP_HINT)),
        };
        if let Some((m, hint)) = refused {
            let _ = boot.run_app();
            return fail(cli, cmd, ErrorKind::TargetAmbiguous, m, Some(hint));
        }
    }
    // en: An ELF linked for more RAM than the part has would be written and then fail at its
    // first instruction (see `check_ram`). The chip id is the one the write reads anyway.
    // ja: 石の RAM より大きくリンクされた ELF は止める。chip id は書き込みでどのみち読むもの。
    if let Some(chip_id) = boot.chip_id()
        && let Ok(bytes) = std::fs::read(file)
        && let Err((m, hint)) = crate::cmd_target::check_ram(
            &ch32rv_target::Db::builtin(),
            chip_id,
            cli.chip.as_deref(),
            &bytes,
        )
    {
        // Nothing written: the application in flash is started again, not left in the bootloader.
        let m = match boot.run_app() {
            Ok(()) => format!("{m} (nothing written; the application in flash was started again)"),
            Err(_) => m,
        };
        return fail(cli, cmd, ErrorKind::Usage, m, Some(hint));
    }
    // Too large for the part: said before "writing ...", and back to the application as above.
    if let Err(e) = boot.check_size(image.len()) {
        let _ = boot.run_app();
        return hid_error(cli, cmd, e);
    }
    // en: What is going on, on stderr whatever --progress says (the IDE runs with none and shows
    // only stderr): the size, every quarter of the sectors, and the start of the application -
    // "bootloader found" alone did not say a write was under way (14 KiB takes a few seconds).
    // ja: 何をしているかを stderr に(--progress に関わらず。IDE は none で、stderr しか見せない)。
    // 大きさ、sector の 4 分の 1 ごと、アプリの起動。「bootloader found」だけでは書いているのか分からなかった。
    let say = !cli.json;
    if say {
        eprintln!(
            "writing {} bytes through the HID bootloader ...",
            image.len()
        );
    }
    let mut quarter = 0;
    let report = match boot.flash_with_progress(&image, true, &mut |done, total| {
        let q = done * 4 / total.max(1);
        if say && q > quarter && done < total {
            quarter = q;
            eprintln!("  {}% ({done} / {total} pages)", q * 25);
        }
        if say && done == total {
            eprintln!("  100%, verified; starting the application");
        }
    }) {
        Ok(report) => report,
        Err(e) => return hid_error(cli, cmd, e),
    };

    if cli.json {
        let mut env = ResultEnvelope::success(cmd);
        env.result = Some(serde_json::json!({
            "flash": {
                "bytes": report.bytes,
                "programmer": "hid",
                // The bootloader does not say which chip it runs on; the chip id it reads does.
                "family": null,
                "part": report.part,
                "usb": format!("{:04x}:{:04x}", report.vid, report.pid),
                "sectors_written": report.sectors_written,
                "sector_size": report.page_size,
                "rewritten": report.rewritten,
                "skipped": false,
                "scope": erase.as_str(),
                "verified": true,
                "running": true,
            }
        }));
        if erase == EraseMode::KeepStore
            && let Some(r) = env.result.as_mut()
        {
            // The HID bootloader takes a raw bin: no STORE is ever named.
            r["flash"]["store"] = store_untouched(None);
        }
        crate::print_envelope(&env)
    } else {
        println!(
            "flashed {} byte(s){} through {:04x}:{:04x}: {} page(s) of {} B changed{}, verified, application started",
            report.bytes,
            report
                .part
                .as_deref()
                .map_or(String::new(), |p| format!(" to {p}")),
            report.vid,
            report.pid,
            report.sectors_written,
            report.page_size,
            if report.rewritten > 0 {
                format!(" ({} written again)", report.rewritten)
            } else {
                String::new()
            }
        );
        ExitCode::SUCCESS
    }
}

/// The HID bootloader's discovery address: `ch32rv-hid://<bus>-<ports>`.
pub(crate) const HID_SCHEME: &str = "ch32rv-hid://";

/// en: The USB position `boot hid flash --device` names: `ch32rv-hid://<topology>` or
/// `topology:<topology>` (a bootloader has no serial). Else the message and the hint.
/// ja: `--device` の位置。bootloader は serial を持たないので位置だけ。
pub(crate) fn hid_position(d: &str) -> Result<&str, (String, String)> {
    match d
        .strip_prefix(HID_SCHEME)
        .or_else(|| d.strip_prefix("topology:"))
    {
        Some(t) if !t.is_empty() => Ok(t),
        _ => Err((
            format!("--device `{d}`: a HID bootloader is selected by position only"),
            "use --device ch32rv-hid://<bus>-<ports> or topology:<bus>-<ports>".to_owned(),
        )),
    }
}

/// en: How long a bootloader asked for (DFU_DETACH / CMD 'B') is waited for at least (it shows
/// up in 0.3-0.6 s). ja: 頼んだ bootloader を待つ最短時間。
const SOFTUSB_BOOT_WAIT: Duration = Duration::from_secs(3);

/// en: How an application was asked for its bootloader. ja: アプリへの頼み方。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Asked {
    /// DFU_DETACH to its DFU run-time interface named `CH32RV`.
    Dfu,
    /// The HID serial's CMD 'B' frame (ArduinoCore-CH32RV's SerialSoftUSB).
    BootCmd,
}

impl Asked {
    /// en: How long the application may stay before it is asked again, and how many requests go
    /// out in all. DFU_DETACH: 0.5 s, 4 (one lost to an application still coming up after its
    /// previous restart). CMD 'B': the SET is already tried again when it fails and the
    /// application reboots once its status stage is done, so one more after 1 s covers a status
    /// stage whose ACK was lost. ja: 頼み直すまでの時間と合計の回数。
    fn again(self) -> (Duration, u32) {
        match self {
            Asked::Dfu => (Duration::from_millis(500), 4),
            Asked::BootCmd => (Duration::from_secs(1), 2),
        }
    }

    fn what(self) -> &'static str {
        match self {
            Asked::Dfu => "DFU_DETACH",
            Asked::BootCmd => "the HID serial's CMD 'B'",
        }
    }
}

/// en: Ask the software-USB application at `topology` (or the only one) for its bootloader:
/// DFU_DETACH when it has a DFU run-time interface named `CH32RV`, else the HID serial's CMD
/// 'B'. `Ok(None)`: no application to ask. ja: その位置のソフトウェア USB のアプリに bootloader
/// を頼む。DFU run-time があれば DFU_DETACH、無ければ HID シリアルの CMD 'B'。
fn ask_soft_usb_app(topology: Option<&str>) -> Result<Option<Asked>, String> {
    let dfu = match detach_soft_usb_app(topology) {
        Ok(true) => return Ok(Some(Asked::Dfu)),
        Ok(false) => None,
        Err(e) => Some(e),
    };
    match crate::hid_serial::request_bootloader(topology) {
        Ok(true) => Ok(Some(Asked::BootCmd)),
        Ok(false) => dfu.map_or(Ok(None), |e| Err(format!("DFU_DETACH: {e}"))),
        Err(e) => Err(dfu.map_or(e.clone(), |d| format!("DFU_DETACH: {d}; CMD 'B': {e}"))),
    }
}

/// en: Send DFU_DETACH to the one software-USB application (see
/// [`crate::cmd_isp::is_soft_usb_app`]) at `topology`, or the only one when no position is
/// named. `Ok(false)`: none (or more than one) to send it to. A device that drops off before the
/// status stage still detaches, so only a failure to open it is an error. Replay never sends.
/// ja: その位置の(位置が無ければ唯一の)ソフトウェア USB のアプリへ DFU_DETACH を送る。居なければ
/// (2 台以上でも)`Ok(false)`。status stage の前に切れても detach はするので、開けないときだけエラー。
fn detach_soft_usb_app(topology: Option<&str>) -> Result<bool, String> {
    if ch32rv_usb::replay::active() {
        return Ok(false);
    }
    // Nothing there to detach: known without listing every device.
    #[cfg(target_os = "linux")]
    if topology.is_some_and(|t| !ch32rv_usb::hidraw::dfu_runtime_at(t)) {
        return Ok(false);
    }
    let mut apps = ch32rv_usb::enumerate()
        .unwrap_or_default()
        .into_iter()
        .filter(|d| {
            crate::cmd_isp::is_soft_usb_app(d) && topology.is_none_or(|t| d.topology() == t)
        });
    let (Some(app), None) = (apps.next(), apps.next()) else {
        return Ok(false);
    };
    let Some(intf) = app.dfu_runtime_interface() else {
        return Ok(false);
    };
    match app.dfu_detach(intf, crate::cmd_isp::DETACH_TIMEOUT_MS) {
        // en: On Linux the USB node of a sketch's own VID:PID is the user's only through
        // 60-ch32rv.rules (its DFU run-time interface rule). ja: Linux ではスケッチの VID:PID の
        // USB ノードは 60-ch32rv.rules(DFU run-time の規則)でだけ使える。
        Err(e @ ch32rv_usb::UsbError::AccessDenied(_)) if cfg!(target_os = "linux") => Err(
            format!("{e} (install the udev rules: ch32rv doctor --emit-udev)"),
        ),
        Err(
            e @ (ch32rv_usb::UsbError::Open(_)
            | ch32rv_usb::UsbError::AccessDenied(_)
            | ch32rv_usb::UsbError::Busy(_)),
        ) => Err(e.to_string()),
        _ => Ok(true),
    }
}

/// en: Whether a device is at `topology` that is no application to ask for its bootloader.
/// ja: `topology` に、bootloader を頼める相手ではない device が居るか。
fn no_entry_at(topology: &str) -> bool {
    #[cfg(target_os = "linux")]
    if !ch32rv_usb::hidraw::device_at(topology) {
        return false;
    }
    ch32rv_usb::enumerate().is_ok_and(|v| {
        let here: Vec<_> = v.iter().filter(|d| d.topology() == topology).collect();
        !here.is_empty() && !here.iter().any(|d| crate::cmd_isp::is_soft_usb_app(d))
    }) && !crate::hid_serial::list()
        .iter()
        .any(|f| f.kind == crate::hid_serial::Kind::App && f.topology.as_deref() == Some(topology))
}

/// en: Open the bootloader, waiting up to `wait` for it to appear. The bootloader is entered by
/// hand (UIAPduino: RESET held while plugging in, then released at once), so the first miss
/// prints how, once, on stderr - also under `--progress none`, since the IDE shows only that.
/// Right after it appears the OS may not have granted access to the node yet, so open failures
/// are retried too once we have been waiting. Replay never waits. An application not asked yet is
/// asked also when it only shows up meanwhile: a board on its way back from the write before
/// (refused, say) takes about a second to be there again.
/// ja: bootloader を最大 `wait` 待って開く。入るのは手動なので、最初に見つからなかったときに
/// 入り方を stderr へ 1 回出す(IDE はそれしか見せないので `--progress none` でも出す)。現れた
/// 直後は OS がノードの権限をまだ付けていないことがあるので、待っていた場合は open の失敗も再試行する。
/// まだ頼んでいなければ、待つ間に現れたアプリにも頼む(直前の書き込みを断った後などは、ボードが
/// 戻るのに 1 秒ほどかかる)。
fn open_waiting(
    usb_id: Option<(u16, u16)>,
    topology: Option<&str>,
    wait: Duration,
) -> Result<HidBoot, HidBootError> {
    let started = Instant::now();
    let mut deadline = started + wait;
    let mut waiting = false;
    let id = usb_id.map_or("1209:b803 or 1209:b003".to_owned(), |(v, p)| {
        format!("{v:04x}:{p:04x}")
    });
    // Whether the user knows what is waited for: the request sent, or the RESET hint.
    let mut told = false;
    // When to look for an application to ask again, and why the last one could not be asked.
    let mut next_ask = started;
    let mut not_asked: Option<String> = None;
    // When the application was asked for its bootloader (and the RESET hint is still to come).
    let mut asked_at: Option<Instant> = None;
    // How, the last request and how many went out.
    let mut how = Asked::Dfu;
    let mut last_ask = Instant::now();
    let mut asks = 0u32;
    let mut countdown = crate::cmd_isp::Countdown::new(deadline);
    // When a bootloader there from the start first failed.
    let mut failing: Option<Instant> = None;
    loop {
        let err = match HidBoot::open_at(usb_id, topology) {
            Ok(boot) => {
                let (v, p) = boot.usb_id();
                if waiting {
                    eprintln!(
                        "bootloader found ({v:04x}:{p:04x}{})",
                        topology.map_or(String::new(), |t| format!(" at {t}"))
                    );
                }
                return Ok(boot);
            }
            Err(e) => e,
        };
        let retry = match err {
            HidBootError::NotFound(..) | HidBootError::NotAt(_) => true,
            HidBootError::Init(_) | HidBootError::Transfer(_) => waiting,
            _ => false,
        };
        // en: One there from the start may be on its way out (the write before it was refused a
        // moment ago, and the board is restarting), or be so new that its node is not this
        // user's yet: look again for a second. ja: 始めから居たものは、去るところ(直前の書き込みを
        // 断って再起動中)か、現れたばかりで権限がまだ無いことがある。1 秒は見直す。
        if !retry
            && matches!(err, HidBootError::Transfer(_))
            && !ch32rv_usb::replay::active()
            && failing.get_or_insert_with(Instant::now).elapsed() < Duration::from_secs(1)
        {
            std::thread::sleep(Duration::from_millis(50));
            continue;
        }
        if !retry || ch32rv_usb::replay::active() {
            return Err(err);
        }
        // en: Not there yet: a software-USB application - the one at `topology` when one is
        // named, as the IDE's `ch32rv-hid://` port does - is asked for its bootloader (DFU_DETACH
        // to a DFU run-time interface named `CH32RV` at low speed, ArduinoCore-CH32RV's
        // CH32RVSoftUsbDevice; else the HID serial's CMD 'B', its SerialSoftUSB), which shows up
        // at the same position in under a second, also with no --wait.
        // ja: まだ居ない: ソフトウェア USB のアプリ(位置の指定があればその位置のもの)に bootloader
        // を頼む(DFU_DETACH、無ければ HID シリアルの CMD 'B')。同じ位置に、--wait が無くても
        // 1 秒足らずで bootloader が出る。
        let missing = matches!(err, HidBootError::NotFound(..) | HidBootError::NotAt(_));
        if asks == 0 && missing && Instant::now() >= next_ask {
            let asked = ask_soft_usb_app(topology);
            // Looking for an application lists every device, but for a position on Linux.
            next_ask = Instant::now()
                + match &asked {
                    Ok(_) if cfg!(target_os = "linux") && topology.is_some() => Duration::ZERO,
                    Ok(_) => Duration::from_secs(1),
                    Err(_) => Duration::from_millis(300),
                };
            not_asked = None;
            match asked {
                Ok(Some(a)) => {
                    how = a;
                    deadline = deadline.max(Instant::now() + SOFTUSB_BOOT_WAIT);
                    countdown = crate::cmd_isp::Countdown::new(deadline);
                    asked_at = Some(Instant::now());
                    last_ask = Instant::now();
                    asks = 1;
                    told = true;
                    eprintln!(
                        "sent the application {}; waiting for its HID bootloader ({id}) ...",
                        a.what()
                    );
                }
                Ok(None) => {}
                Err(e) => not_asked = Some(e),
            }
        }
        // en: A request lost on the way looks like one taken: while the application is still
        // there a while on (its bootloader shows up 0.3-0.6 s after one taken, and the
        // application is gone at once), ask again the same way (see `Asked::again`). Once it has
        // gone, nothing is sent.
        // ja: 途中で失われた依頼は届いたものと区別できない。しばらくたってもアプリが居れば同じ方法で
        // 頼み直す(`Asked::again`)。消えていれば何も送らない。
        else if asked_at.is_some() && asks < how.again().1 && last_ask.elapsed() >= how.again().0
        {
            last_ask = Instant::now();
            let sent = match how {
                Asked::Dfu => detach_soft_usb_app(topology),
                Asked::BootCmd => crate::hid_serial::request_bootloader(topology),
            };
            if let Ok(true) = sent {
                asks += 1;
            }
        }
        // en: Asked, but no bootloader came (a factory one does not stay; a board may have
        // none): as the waiting port does - the RESET hint, and on the IDE's `ch32rv-hid://`
        // port the waiting port's time to bring it up by hand.
        // ja: 頼んだが bootloader が出ない(出荷時のものは留まらない。無い板もある): 待つポートと同じく
        // RESET の案内。IDE の `ch32rv-hid://` の port では手で入れる時間も待つ。
        if asked_at.is_some_and(|t| t.elapsed() >= SOFTUSB_BOOT_WAIT) {
            asked_at = None;
            if topology.is_some() {
                deadline = deadline.max(Instant::now() + crate::cmd_isp::BOOT_WAIT);
                countdown = crate::cmd_isp::Countdown::new(deadline);
            }
            if Instant::now() < deadline {
                eprintln!(
                    "the HID bootloader did not appear on USB; waiting up to {} s more",
                    deadline.saturating_duration_since(Instant::now()).as_secs()
                );
                eprintln!("  {}", hid_entry(topology.is_some()));
                eprintln!("  (a board with no HID bootloader is written over a debug probe)");
                // en: Seen now and then on Windows with a software-USB board (2 of 75, 1 of 16):
                // the bootloader is up, but Windows did not start it. A reset brings it back.
                // ja: Windows でソフト USB の板にまれに起きる。bootloader は出ているが開始に失敗。
                if cfg!(windows) {
                    eprintln!(
                        "  (Windows sometimes fails to start it, \"Code 10\" in Device Manager: reset the board or plug it in again, then upload again)"
                    );
                }
            }
        }
        let over = Instant::now() >= deadline;
        // en: Said a second on, or at the end: an application just coming up can be asked by then.
        // ja: 1 秒たってから(か最後に)言う。現れかけのアプリなら、それまでに頼める。
        if !told && (over || started.elapsed() >= Duration::from_secs(1)) {
            told = true;
            if let Some(e) = &not_asked {
                eprintln!("could not ask the application for its bootloader: {e}");
            } else if let Some(t) = topology.filter(|t| !over && no_entry_at(t)) {
                // en: Why, so the RESET hint that follows is not a mystery ([core]: a sketch with
                // neither entry). ja: 続く RESET の案内が唐突にならないように理由を言う。
                eprintln!(
                    "the application at {t} has neither a DFU run-time interface named CH32RV \
                     nor the HID serial, so it cannot be sent to its bootloader"
                );
            }
            if !over {
                eprintln!(
                    "waiting up to {} s for the HID bootloader ({id}) ...",
                    wait.as_secs()
                );
                eprintln!("  {}", hid_entry(topology.is_some()));
            }
        }
        if over {
            return Err(err);
        }
        waiting = true;
        countdown.tick();
        // en: Closer while an asked application's bootloader is due (it shows up in under a
        // second, and on Linux a look at the position is a few sysfs reads).
        // ja: 頼んだ bootloader を待つ間は細かく(1 秒足らずで出る。Linux では位置を見るのは sysfs だけ)。
        std::thread::sleep(Duration::from_millis(if asked_at.is_some() {
            50
        } else {
            200
        }));
    }
}

pub(crate) fn parse_usb_id(value: &str) -> Result<(u16, u16), String> {
    let Some((vid, pid)) = value.split_once(':') else {
        return Err(format!("invalid USB ID `{value}`"));
    };
    if pid.contains(':') {
        return Err(format!("invalid USB ID `{value}`"));
    }
    let vid = u16::from_str_radix(vid.trim_start_matches("0x"), 16)
        .map_err(|_| format!("invalid VID in `{value}`"))?;
    let pid = u16::from_str_radix(pid.trim_start_matches("0x"), 16)
        .map_err(|_| format!("invalid PID in `{value}`"))?;
    Ok((vid, pid))
}

/// en: How a board's HID bootloader is entered by hand, which depends on the bootloader: the
/// UIAPduino's (1209:b803) on a short RESET at plug-in, rv003usb's (1209:b003, e.g. WeAct's V006
/// boards) on the key it reads held at plug-in. It said only the UIAPduino's way before.
/// ja: HID bootloader への手での入り方。bootloader で違う(UIAPduino は挿すときの短い RESET、
/// rv003usb は挿すときに押したキー)。以前は UIAPduino のやり方だけ言っていた。
const HID_ENTRY: &str = "UIAPduino (1209:b803): hold RESET, plug in USB, and release RESET right away; an rv003usb board (1209:b003): plug in USB holding the key its bootloader reads (KEY / BOOT)";

/// en: [`HID_ENTRY`], and the way through a running sketch when no position was named: at a named
/// one, a sketch that can be asked was asked. ja: 手での入り方。位置の指定が無いときは、動いている
/// スケッチの port から書く方法も添える(位置の指定があれば、頼めるスケッチにはもう頼んである)。
fn hid_entry(at_position: bool) -> String {
    if at_position {
        return HID_ENTRY.to_owned();
    }
    format!(
        "{HID_ENTRY}; or name the port of a running sketch that has the HID serial or a DFU \
         run-time interface, which is asked for its bootloader"
    )
}

fn hid_error(cli: &Cli, cmd: &str, error: HidBootError) -> ExitCode {
    let kind = match error {
        HidBootError::NotFound(..) | HidBootError::NotAt(_) => ErrorKind::DeviceNotFound,
        HidBootError::Ambiguous(_) => ErrorKind::DeviceAmbiguous,
        HidBootError::Init(_) | HidBootError::Transfer(_) => ErrorKind::DeviceOpenFailed,
        HidBootError::ReadProtected(_) => ErrorKind::TargetProtected,
        HidBootError::UnknownChip(_) => ErrorKind::TargetNotInDb,
        HidBootError::Verify(_) => ErrorKind::VerifyMismatch,
        HidBootError::ImageTooLarge { .. } | HidBootError::Payload => ErrorKind::Usage,
        HidBootError::Timeout | HidBootError::FlashLocked(_) | HidBootError::FlashStatus(_) => {
            ErrorKind::TransferFailed
        }
    };
    let hint = match error {
        HidBootError::NotFound(..) | HidBootError::NotAt(_) => Some(format!(
            "{}; --wait <SECS> waits longer (a board with no HID bootloader is written over a debug probe)",
            hid_entry(matches!(error, HidBootError::NotAt(_)))
        )),
        // en: The HID bootloader has no way to turn read protection off (--unprotect included):
        // a debug probe does. ja: HID の bootloader には保護を外す手段が無い(--unprotect でも)。
        HidBootError::ReadProtected(_) => Some(
            "the HID bootloader cannot turn read protection off (--unprotect cannot either): over a debug probe, `ch32rv recover --method unprotect` (erases code flash)".to_owned(),
        ),
        HidBootError::Init(_) | HidBootError::Transfer(_) => Some(if cfg!(target_os = "linux") {
            "check permissions: the udev rules from `ch32rv doctor --emit-udev`; if the board was unplugged or reset, enter the bootloader again".to_owned()
        } else {
            format!("if the board was unplugged or reset, enter the bootloader again: {HID_ENTRY}")
        }),
        HidBootError::Timeout | HidBootError::FlashStatus(_) => Some(format!(
            "enter the bootloader again and retry: {HID_ENTRY}"
        )),
        HidBootError::Ambiguous(_) => Some("connect only the board to be written".to_owned()),
        HidBootError::UnknownChip(_) => {
            Some("name the chip with --chip (a part number or a family) if you know it".to_owned())
        }
        _ => None,
    };
    fail(cli, cmd, kind, error.to_string(), hint.as_deref())
}

// ---- USB DFU 1.1 download ----

/// en: The DFU device `--device` names (an application's forms of `isp --device`), else the only
/// one present with a DFU run-time or DFU-mode interface.
/// ja: `--device` が名指す DFU の device(`isp --device` のアプリの書き方)。無ければ唯一の DFU device。
fn dfu_device(
    cli: &Cli,
    cmd: &str,
    device: Option<&str>,
) -> Result<ch32rv_usb::UsbDeviceInfo, ExitCode> {
    if let Some(sel) = device {
        return crate::cmd_isp::usb_device(cli, cmd, sel).map(|a| a.dev);
    }
    let all = ch32rv_usb::enumerate()
        .map_err(|e| fail(cli, cmd, ErrorKind::DeviceOpenFailed, e.to_string(), None))?;
    let mut dfu: Vec<_> = all
        .into_iter()
        .filter(|d| d.dfu_runtime_interface().is_some() || d.dfu_mode_interface().is_some())
        .collect();
    match dfu.len() {
        1 => Ok(dfu.remove(0)),
        0 => Err(fail(
            cli,
            cmd,
            ErrorKind::DeviceNotFound,
            "no USB device with a DFU interface is connected".to_owned(),
            Some("is the application running with its DFU run-time interface?"),
        )),
        n => Err(fail(
            cli,
            cmd,
            ErrorKind::TargetAmbiguous,
            format!(
                "{n} USB devices have a DFU interface: {}",
                dfu.iter()
                    .map(|d| format!("topology:{} ({})", d.topology(), d.usb_id()))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Some("name one with --device topology:<bus>-<ports> or VID:PID:SERIAL"),
        )),
    }
}

/// How long an application that still runs after DFU_DETACH is left before it is asked again (it
/// may take the request's `wValue`, 1 s, to leave), and how often it is asked in all.
const DETACH_AGAIN: Duration = Duration::from_secs(2);
const DETACH_SENDS: u32 = 3;

/// en: Send DFU_DETACH to `dev`'s run-time interface and say so. `Ok` is what the device
/// answered (`ok`, or how the transfer failed): it may leave before the status stage, so a failed
/// transfer is no error. An `Err` means
/// the device could not be opened and nothing was sent. A device that has just enumerated is not
/// ours until udev has granted its node: that is waited out (3 s; a busy one in `dfu_detach`).
/// ja: DFU_DETACH を送り、相手の答えと一緒に伝える。status stage の前に切れることがあるので、転送の
/// 失敗はエラーにしない。`Err` は開けず何も送っていないとき。列挙直後の権限待ちは 3 秒待つ(使用中は `dfu_detach` が待つ)。
pub(crate) fn send_detach(
    cli: &Cli,
    dev: &ch32rv_usb::UsbDeviceInfo,
    intf: u8,
) -> Result<String, String> {
    use ch32rv_usb::UsbError;
    let deadline = Instant::now() + Duration::from_secs(3);
    let answer = loop {
        match dev.dfu_detach(intf, crate::cmd_isp::DETACH_TIMEOUT_MS) {
            Ok(()) => break "ok".to_owned(),
            Err(UsbError::AccessDenied(_)) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e @ (UsbError::Open(_) | UsbError::AccessDenied(_) | UsbError::Busy(_))) => {
                let udev = if cfg!(target_os = "linux") && matches!(e, UsbError::AccessDenied(_)) {
                    " (install the udev rules: ch32rv doctor --emit-udev)"
                } else {
                    ""
                };
                return Err(format!("DFU_DETACH not sent: {e}{udev}"));
            }
            Err(e) => break e.to_string(),
        }
    };
    if !cli.json {
        eprintln!(
            "sent DFU_DETACH to topology:{} (interface {intf}; answer: {answer})",
            dev.topology()
        );
    }
    Ok(answer)
}

/// en: The device in DFU mode: `dev` itself, or - after DFU_DETACH to its run-time interface -
/// the device that comes back with a DFU-mode interface, matched by serial (else by VID:PID),
/// opened once the OS lets us (udev grants the new node a moment later).
/// ja: DFU mode の device。run-time なら DFU_DETACH して、DFU mode で出直した device を serial
/// (無ければ VID:PID)で探し、OS が開かせてくれるまで待って開く。
fn enter_dfu_mode(
    cli: &Cli,
    cmd: &str,
    dev: ch32rv_usb::UsbDeviceInfo,
) -> Result<ch32rv_usb::dfu::DfuMode, ExitCode> {
    let err = |kind, m: String| fail(cli, cmd, kind, m, None);
    let dev = if dev.dfu_mode_interface().is_some() {
        dev
    } else {
        let Some(intf) = dev.dfu_runtime_interface() else {
            return Err(err(
                ErrorKind::CapabilityUnsupported,
                format!("topology:{} has no DFU interface", dev.topology()),
            ));
        };
        let mut answer =
            send_detach(cli, &dev, intf).map_err(|e| err(ErrorKind::DeviceOpenFailed, e))?;
        let mut sent = 1;
        let (serial, id) = (dev.serial().map(str::to_owned), (dev.vid(), dev.pid()));
        let same = |d: &ch32rv_usb::UsbDeviceInfo| match &serial {
            Some(s) => d.serial() == Some(s.as_str()),
            None => (d.vid(), d.pid()) == id,
        };
        let mut again = Instant::now() + DETACH_AGAIN;
        let mut deadline = Instant::now() + Duration::from_secs(10);
        loop {
            std::thread::sleep(Duration::from_millis(200));
            let all = ch32rv_usb::enumerate().unwrap_or_default();
            if let Some(d) = all
                .iter()
                .find(|d| d.dfu_mode_interface().is_some() && same(d))
            {
                break d.clone();
            }
            // en: Still the application, where it was: the request did not reach it, so ask again.
            // ja: まだ同じ位置にアプリのまま居る = 要求が届いていない。もう一度頼む。
            if sent < DETACH_SENDS
                && Instant::now() > again
                && let Some((d, i)) = all
                    .iter()
                    .filter(|d| same(d) && d.topology() == dev.topology())
                    .find_map(|d| Some((d, d.dfu_runtime_interface()?)))
            {
                if let Ok(a) = send_detach(cli, d, i) {
                    answer = a;
                    sent += 1;
                    deadline = Instant::now() + Duration::from_secs(10);
                }
                again = Instant::now() + DETACH_AGAIN;
            }
            if Instant::now() > deadline {
                return Err(err(
                    ErrorKind::DeviceNotFound,
                    format!(
                        "no DFU-mode device came back within 10 s of DFU_DETACH (sent {sent} time(s), last answer: {answer})"
                    ),
                ));
            }
        }
    };
    // en: A device that just came back is often not ours yet: udev grants the node a moment
    // later (access denied), and a system service may open it to look at it first (fwupd
    // probes DFU devices - the interface is busy). Both pass; wait them out.
    // ja: 出直したばかりの device はすぐには開けない。udev の権限付けが少し遅れ(access denied)、
    // システムのサービス(fwupd は DFU の device を調べる)が先に開くこともある(busy)。待つ。
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match ch32rv_usb::dfu::DfuMode::open(&dev) {
            Ok(m) => return Ok(m),
            Err(ch32rv_usb::UsbError::AccessDenied(_) | ch32rv_usb::UsbError::Busy(_))
                if Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(250));
            }
            Err(e) => return Err(err(ErrorKind::DeviceOpenFailed, e.to_string())),
        }
    }
}

/// `boot dfu flash`: write `file` through DFU 1.1, block 0 at the image's lowest address.
pub fn dfu_flash(
    cli: &Cli,
    file: &std::path::Path,
    format: ch32rv_contract::policy::ImageFormat,
    at: Option<&str>,
    device: Option<&str>,
    erase: EraseMode,
) -> ExitCode {
    const CMD: &str = "boot.dfu.flash";
    const BASE: u32 = ch32rv_flash::CODE_FLASH_START;
    if let Some(c) = refuse_erase(cli, CMD, "DFU", erase) {
        return c;
    }
    let bytes = match std::fs::read(file) {
        Ok(b) => b,
        Err(e) => {
            return fail(
                cli,
                CMD,
                ErrorKind::Usage,
                format!("cannot read {}: {e}", file.display()),
                None,
            );
        }
    };
    let at = match at.map(crate::parse::u32_addr).transpose() {
        Ok(a) => a,
        Err(m) => return fail(cli, CMD, ErrorKind::Usage, m, None),
    };
    let image = match crate::cmd_flash::parse_image(&bytes, format, file, at, BASE) {
        Ok(i) => i,
        Err(e) => return fail(cli, CMD, ErrorKind::Usage, e.to_string(), None),
    };
    // Block 0 is where the running sketch was linked (H41x: 0x08000000 or an App Start slot
    // such as 0x0809E000; elsewhere 0x08000000). The device does not report it, so the image's
    // lowest address stands for it: the image laid flat from there, gaps 0xff.
    let lo = image.segments.iter().map(|s| s.addr).min().unwrap_or(BASE);
    let end = image
        .segments
        .iter()
        .map(|s| s.addr + s.data.len() as u32)
        .max()
        .unwrap_or(BASE);
    if lo < BASE || end <= lo {
        return fail(
            cli,
            CMD,
            ErrorKind::Usage,
            "the image does not lie in code flash".to_owned(),
            None,
        );
    }
    let mut flat = vec![0xffu8; (end - lo) as usize];
    for s in &image.segments {
        let o = (s.addr - lo) as usize;
        flat[o..o + s.data.len()].copy_from_slice(&s.data);
    }
    if cli.dry_run {
        println!(
            "would write {} byte(s) through DFU, block 0 = {lo:#010x}",
            flat.len()
        );
        return ExitCode::SUCCESS;
    }
    let dev = match dfu_device(cli, CMD, device) {
        Ok(d) => d,
        Err(c) => return c,
    };
    let dfu = match enter_dfu_mode(cli, CMD, dev) {
        Ok(m) => m,
        Err(c) => return c,
    };
    let fail_t = |m: String| fail(cli, CMD, ErrorKind::TransferFailed, m, None);
    if let Err(e) = dfu.reset_state() {
        return fail_t(format!(
            "preparing the DFU device for the download failed: {e}"
        ));
    }
    let started = Instant::now();
    let size = usize::from(dfu.transfer_size);
    let mut block: u16 = 0;
    for chunk in flat.chunks(size) {
        if let Err(e) = dfu.download(block, chunk) {
            return fail_t(format!("the DFU download stopped at block {block}: {e}"));
        }
        block = block.wrapping_add(1);
    }
    if let Err(e) = dfu.finish(block) {
        return fail_t(format!("finishing the DFU download failed: {e}"));
    }
    let secs = started.elapsed().as_secs_f64();
    if cli.json {
        let mut env = ResultEnvelope::success(CMD);
        env.result = Some(serde_json::json!({
            "flash": {
                "bytes": flat.len(),
                "programmer": "dfu",
                "address": format!("{lo:#010x}"),
                // DFU names no chip, erases what it is sent by itself, reads nothing back and
                // restarts the device on its own after manifestation.
                "family": null,
                "skipped": false,
                "scope": erase.as_str(),
                "verified": null,
                "running": null,
                "blocks": block,
                "transfer_size": dfu.transfer_size,
                "seconds": secs,
            }
        }));
        if erase == EraseMode::KeepStore
            && let Some(r) = env.result.as_mut()
        {
            r["flash"]["store"] = store_untouched(ch32rv_flash::store_region(&bytes, BASE));
        }
        crate::print_envelope(&env)
    } else {
        println!(
            "wrote {} bytes through DFU in {secs:.2} s ({block} block(s) of {size}); the device manifests and restarts",
            flat.len()
        );
        ExitCode::SUCCESS
    }
}

/// `boot dfu info`: the DFU device, its interfaces and (in DFU mode) its state.
pub fn dfu_info(cli: &Cli, device: Option<&str>) -> ExitCode {
    const CMD: &str = "boot.dfu.info";
    let dev = match dfu_device(cli, CMD, device) {
        Ok(d) => d,
        Err(c) => return c,
    };
    let runtime = dev.dfu_runtime_interface();
    let mode = dev.dfu_mode_interface();
    let detail = mode
        .and_then(|_| ch32rv_usb::dfu::DfuMode::open(&dev).ok())
        .map(|m| (m.transfer_size, m.manifestation_tolerant, m.status().ok()));
    if cli.json {
        let mut env = ResultEnvelope::success(CMD);
        env.result = Some(serde_json::json!({
            "usb": dev.usb_id(),
            "topology": dev.topology(),
            "serial": dev.serial(),
            "runtime_interface": runtime,
            "dfu_interface": mode,
            "transfer_size": detail.map(|d| d.0),
            "manifestation_tolerant": detail.map(|d| d.1),
            "state": detail.and_then(|d| d.2).map(|s| s.state),
        }));
        return crate::print_envelope(&env);
    }
    println!("usb:      {} at topology:{}", dev.usb_id(), dev.topology());
    println!("serial:   {}", dev.serial().unwrap_or("-"));
    match (runtime, mode) {
        (_, Some(i)) => println!("dfu:      DFU mode (interface {i})"),
        (Some(i), None) => {
            println!("dfu:      run-time (interface {i}); `boot dfu flash` detaches it first")
        }
        (None, None) => println!("dfu:      none"),
    }
    if let Some((size, tolerant, status)) = detail {
        println!("transfer: {size} bytes per block, manifestation tolerant: {tolerant}");
        if let Some(s) = status {
            println!("state:    {} (status {})", s.state, s.status);
        }
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn parses_usb_id() {
        assert_eq!(parse_usb_id("1209:b803"), Ok((0x1209, 0xb803)));
        assert_eq!(parse_usb_id("0x1209:0xb003"), Ok((0x1209, 0xb003)));
        assert!(parse_usb_id("1209").is_err());
        assert!(parse_usb_id("1209:b803:x").is_err());
    }

    #[test]
    fn hid_device_is_a_position() {
        assert_eq!(hid_position("ch32rv-hid://3-2.4"), Ok("3-2.4"));
        assert_eq!(hid_position("topology:3-2.4"), Ok("3-2.4"));
        for bad in [
            "hid://3-2.4",
            "1209:b803",
            "/dev/ttyACM0",
            "ch32rv-hid://",
            "ch32rv-app://3-2.4",
        ] {
            assert!(hid_position(bad).is_err(), "{bad}");
        }
    }
}
