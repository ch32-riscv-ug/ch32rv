//! en: `boot uf2`: bootloaders that are a USB drive taking UF2 files (Microsoft's UF2
//! specification; TinyUF2, as the XIAO CH32X035 leaves the factory with). `flash` asks a running
//! sketch for the bootloader or waits for its drive, checks that the image is one it starts, and
//! copies it as a UF2 file; the bootloader programs the blocks and restarts into the sketch.
//! `convert` only makes the file.
//! ja: `boot uf2`。UF2 のファイルを受ける USB ドライブになる bootloader(TinyUF2。XIAO CH32X035 は
//! 出荷時からこれ)。`flash` は走っているスケッチに頼むかドライブを待ち、その bootloader が起動できる
//! 像かを確かめて、UF2 のファイルとして写す。書くのと再起動は bootloader がする。`convert` は
//! ファイルを作るだけ。

use std::io::Write;
use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use ch32rv_contract::policy::{EraseMode, ImageFormat};
use ch32rv_contract::{ErrorKind, ResultEnvelope};
use ch32rv_flash::{CODE_FLASH_START, Image, Uf2Head};
use ch32rv_usb::UsbDeviceInfo;
use serde_json::{Value, json};

use crate::args::Cli;
use crate::cmd_probe::{fail, fail_with_candidates};
use crate::uf2_drive::{self, Drive, Info};

/// `--device`'s address of a UF2 bootloader's drive, by USB position.
pub(crate) const UF2_SCHEME: &str = "ch32rv-uf2://";

/// The file the image is copied as. Any name does: the bootloader looks at the blocks only.
const FILE_NAME: &str = "CH32RV.UF2";

const ENTRY_HINT: &str = "bring the board's UF2 bootloader up (TinyUF2: two quick resets, or its button held while it is plugged in), or pick the port of the sketch that runs on it";

/// How long a drive may stay unmounted before udisks is asked: a desktop mounts it by itself.
const MOUNT_AFTER: Duration = Duration::from_millis(2500);

/// Written at a time: a failure then tells how far it went (16 blocks, 4 KiB of flash).
const CHUNK: usize = 16 * 512;

/// A refusal before anything is written.
#[derive(Debug)]
struct Refusal {
    kind: ErrorKind,
    msg: String,
    hint: Option<String>,
}

fn refusal(kind: ErrorKind, msg: String, hint: impl Into<Option<String>>) -> Refusal {
    Refusal {
        kind,
        msg,
        hint: hint.into(),
    }
}

impl Refusal {
    fn fail(self, cli: &Cli, cmd: &str) -> ExitCode {
        fail(cli, cmd, self.kind, self.msg, self.hint.as_deref())
    }
}

/// An image file, with what is needed to turn it into UF2.
struct Input {
    image: Image,
    /// The family a UF2 file names.
    family: Option<u32>,
    /// A bin without `--at`: where it goes is not known.
    placed: bool,
}

impl Input {
    /// First and one-past-last byte, from the start of code flash.
    fn span(&self) -> (u32, u32) {
        let of = |a: u32| a.saturating_sub(CODE_FLASH_START);
        let segs = &self.image.segments;
        (
            segs.iter().map(|s| of(s.addr)).min().unwrap_or(0),
            segs.iter()
                .map(|s| of(s.addr).saturating_add(s.data.len() as u32))
                .max()
                .unwrap_or(0),
        )
    }
}

fn read_input(file: &Path, format: ImageFormat, at: Option<&str>) -> Result<Input, Refusal> {
    let usage = |m: String| refusal(ErrorKind::Usage, m, None);
    let bytes =
        std::fs::read(file).map_err(|e| usage(format!("cannot read {}: {e}", file.display())))?;
    // The address as linked (0x4000) or of the memory map (0x0800_4000).
    let at = at
        .map(crate::parse::u32_addr)
        .transpose()
        .map_err(usage)?
        .map(|a| {
            if a < CODE_FLASH_START {
                a + CODE_FLASH_START
            } else {
                a
            }
        });
    let bin = crate::cmd_flash::carries_no_address(&bytes, format, file);
    let image = crate::cmd_flash::parse_image(&bytes, format, file, at, CODE_FLASH_START)
        .map_err(|e| usage(e.to_string()))?;
    if image.segments.is_empty() {
        return Err(usage("the image holds nothing for code flash".to_owned()));
    }
    Ok(Input {
        image,
        family: ch32rv_flash::uf2_head(&bytes).and_then(|h| h.family),
        placed: !bin || at.is_some(),
    })
}

/// `--family`: 0x-hex or decimal, 32 bits.
fn parse_family(s: Option<&str>) -> Result<Option<u32>, Refusal> {
    s.map(crate::parse::u32_addr)
        .transpose()
        .map_err(|m| refusal(ErrorKind::Usage, format!("--family: {m}"), None))
}

/// What the file is written as.
#[derive(Debug, PartialEq, Eq)]
struct Plan {
    family: u32,
    /// What the bootloader calls the first byte of code flash.
    base: u32,
}

/// en: Whether `input` is what the bootloader takes and starts. `takes` is what its `CURRENT.UF2`
/// says (not every one has it): its family, and where the sketch starts. A block of another
/// family or outside the sketch's flash is dropped without a word, so it is refused here.
/// ja: `input` がその bootloader の受けて起動するものか。`takes` は `CURRENT.UF2` の言うこと。
/// family の違う block や範囲外の block は黙って捨てられるので、ここで断る。
fn plan(
    input: &Input,
    family: Option<u32>,
    info: &Info,
    takes: Option<Uf2Head>,
) -> Result<Plan, Refusal> {
    if !input.placed && takes.is_none() {
        return Err(refusal(
            ErrorKind::Usage,
            "a bin carries no address".to_owned(),
            "give the address it is linked at with --at".to_owned(),
        ));
    }
    let theirs = takes.and_then(|t| t.family);
    let Some(ours) = family.or(input.family).or(theirs) else {
        return Err(refusal(
            ErrorKind::Usage,
            "the UF2 family is not known: neither the file nor the drive tells it".to_owned(),
            "name it with --family (CH32X035: 0x699b62ec)".to_owned(),
        ));
    };
    if let Some(t) = theirs.filter(|t| *t != ours) {
        return Err(refusal(
            ErrorKind::TargetAmbiguous,
            format!(
                "the image is for the UF2 family {ours:#010x}; the bootloader takes {t:#010x} only"
            ),
            "build it for this board, or pick the right port".to_owned(),
        ));
    }
    let (start, end) = input.span();
    let base = match takes {
        Some(t) if t.target >= CODE_FLASH_START => CODE_FLASH_START,
        _ => 0,
    };
    if let Some(t) = takes
        && start != t.target - base
    {
        let app = t.target - base;
        return Err(if input.placed {
            refusal(
                ErrorKind::CapabilityUnsupported,
                format!(
                    "the image starts at {start:#x} of code flash; this bootloader starts the sketch at {app:#x}"
                ),
                format!(
                    "build it to start at {:#010x} (the IDE's App Start menu, where the board has one), or write it with the chip's factory ISP bootloader or a debug probe, which replaces this UF2 bootloader",
                    CODE_FLASH_START + app
                ),
            )
        } else {
            refusal(
                ErrorKind::Usage,
                "a bin carries no address".to_owned(),
                format!(
                    "--at {app:#x}, if it is linked there: this bootloader starts the sketch at {app:#x}"
                ),
            )
        });
    }
    if let Some(size) = info.flash_size.filter(|s| end > *s) {
        return Err(refusal(
            ErrorKind::CapabilityUnsupported,
            format!("the image ends at {end:#x} of code flash, past its {size:#x} bytes"),
            None,
        ));
    }
    Ok(Plan { family: ours, base })
}

/// `boot uf2 convert`: make a UF2 file; no device.
pub fn uf2_convert(
    cli: &Cli,
    file: &Path,
    format: ImageFormat,
    at: Option<&str>,
    family: Option<&str>,
    out: &Path,
) -> ExitCode {
    const CMD: &str = "boot.uf2.convert";
    let made = parse_family(family)
        .and_then(|f| Ok((read_input(file, format, at)?, f)))
        .and_then(|(input, f)| {
            let p = plan(&input, f, &Info::default(), None)?;
            Ok((input.image.to_uf2(p.family, p.base), input, p))
        });
    let (uf2, input, p) = match made {
        Ok(x) => x,
        Err(r) => return r.fail(cli, CMD),
    };
    if let Err(e) = std::fs::write(out, &uf2) {
        return fail(
            cli,
            CMD,
            ErrorKind::Usage,
            format!("cannot write {}: {e}", out.display()),
            None,
        );
    }
    let blocks = uf2.len() / 512;
    let start = input.span().0;
    if cli.json {
        let mut env = ResultEnvelope::success(CMD);
        env.result = Some(json!({
            "file": out.display().to_string(),
            "blocks": blocks,
            "address": format!("{start:#010x}"),
            "uf2_family": format!("{:#010x}", p.family),
        }));
        crate::print_envelope(&env)
    } else {
        println!(
            "wrote {}: {blocks} blocks from {start:#010x}, family {:#010x}",
            out.display(),
            p.family
        );
        ExitCode::SUCCESS
    }
}

/// What `--device` led to.
enum Found {
    /// A sketch that can be asked for the bootloader.
    App(Box<UsbDeviceInfo>, Option<String>),
    /// The drive, there or awaited: at this position, or any one.
    Drive(Option<String>),
}

fn resolve(cli: &Cli, cmd: &str, device: Option<&str>) -> Result<Found, ExitCode> {
    let Some(sel) = device else {
        return Ok(Found::Drive(None));
    };
    if let Some(r) = crate::cmd_isp::wait_for_boot(sel) {
        return r
            .map(|()| Found::Drive(None))
            .map_err(|m| fail(cli, cmd, ErrorKind::Usage, m, None));
    }
    let at = sel
        .strip_prefix(UF2_SCHEME)
        .or_else(|| sel.strip_prefix("topology:"));
    let app = |dev: UsbDeviceInfo, port: Option<String>| {
        if dev.has_mass_storage() && !crate::cmd_isp::is_ch32rv_app(&dev) {
            return Found::Drive(Some(dev.topology()));
        }
        Found::App(Box::new(dev), port)
    };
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
        let there = ch32rv_usb::enumerate()
            .map_err(|e| fail(cli, cmd, ErrorKind::DeviceOpenFailed, e.to_string(), None))?
            .into_iter()
            .find(|d| d.topology() == t);
        return Ok(match there {
            // en: Where the drive was, the sketch runs again: ask it.
            // ja: ドライブの居た位置で、またスケッチが走っている。頼む。
            Some(d) => {
                let port = d.serial_ports().into_iter().next();
                app(d, port)
            }
            None => Found::Drive(Some(t.to_owned())),
        });
    }
    match crate::cmd_isp::find_usb_device(sel) {
        Ok(a) => Ok(app(a.dev, a.port)),
        // en: The sketch's port the IDE kept after the board went into its bootloader.
        // ja: 板が bootloader に入った後も IDE に残るスケッチの口。
        Err(m) if m.app_gone() => Ok(Found::Drive(None)),
        Err(m) => Err(m.fail(cli, cmd)),
    }
}

/// en: Ask the sketch for its bootloader: DFU_DETACH, else the 1200 bps touch.
/// ja: スケッチに bootloader を頼む。DFU_DETACH、無ければ 1200 bps。
fn ask(
    cli: &Cli,
    cmd: &str,
    dev: &UsbDeviceInfo,
    port: Option<&str>,
    hint: &str,
) -> Result<(), ExitCode> {
    let at = dev.topology();
    let err = |kind, m: String| fail(cli, cmd, kind, m, Some(hint));
    if let Some(intf) = dev.dfu_runtime_interface() {
        return crate::cmd_boot::send_detach(cli, dev, intf)
            .map(|_| ())
            .map_err(|e| err(ErrorKind::DeviceOpenFailed, e));
    }
    let Some(p) = port else {
        return Err(err(
            ErrorKind::CapabilityUnsupported,
            format!(
                "{} at topology:{at} is no UF2 drive, and has no DFU run-time interface nor serial port to ask for one",
                dev.usb_id()
            ),
        ));
    };
    crate::cmd_isp::touch1200(p).map_err(|e| {
        err(
            ErrorKind::DeviceOpenFailed,
            format!("1200 bps touch on {p}: {e}"),
        )
    })?;
    if !cli.json {
        eprintln!("1200 bps touch on {p} (topology:{at})");
    }
    Ok(())
}

/// What the drives present mean for the one wanted.
#[derive(Debug, PartialEq, Eq)]
enum Pick {
    Ready(Drive),
    /// There, not mounted: `/dev/sda`.
    Unmounted(String),
    /// At the position, but another board's (its Board-ID).
    Other(String),
    Several(Vec<String>),
    Nothing,
}

/// en: The wanted drive among `drives`: at `near`, or any one; of the board `board_id` when it is
/// given. ja: `drives` から目当てのものを選ぶ。`near` の位置か、どれか 1 つ。`--board-id` があればその板。
fn pick(drives: Vec<Drive>, near: Option<&str>, board_id: Option<&str>) -> Pick {
    let here = |d: &Drive| match (near, &d.topology) {
        (Some(n), Some(t)) => n == t,
        // en: No position known (Windows, macOS): any one, as without a position.
        // ja: 位置が分からない(Windows、macOS)。位置を言わないときと同じに、1 つなら。
        _ => true,
    };
    let is_board = |i: &Info| board_id.is_none_or(|b| i.board_id.eq_ignore_ascii_case(b));
    let (up, down): (Vec<Drive>, Vec<Drive>) = drives
        .into_iter()
        .filter(here)
        .partition(|d| d.info.is_some());
    let (mut ours, others): (Vec<Drive>, Vec<Drive>) = up
        .into_iter()
        .partition(|d| d.info.as_ref().is_some_and(is_board));
    if ours.len() > 1 {
        return Pick::Several(
            ours.into_iter()
                .map(|d| match d.topology {
                    Some(t) => format!("{UF2_SCHEME}{t}"),
                    None => d.name,
                })
                .collect(),
        );
    }
    if let Some(d) = ours.pop() {
        return Pick::Ready(d);
    }
    if near.is_some()
        && let Some(i) = others
            .into_iter()
            .filter(|d| d.topology.is_some())
            .find_map(|d| d.info)
    {
        return Pick::Other(i.board_id);
    }
    down.into_iter()
        .find(|d| near.is_some() || d.says_uf2)
        .map_or(Pick::Nothing, |d| Pick::Unmounted(d.name))
}

/// What a flash was asked for, besides the image.
struct Want<'a> {
    board_id: Option<&'a str>,
    wait: Duration,
    /// How this board's bootloader is brought up by hand.
    hint: &'a str,
}

/// en: Wait for the drive (`near`, or any one). `asked`: a sketch was asked for it, so the user is
/// told nothing to do. ja: ドライブを待つ。`asked`: スケッチに頼んだ後なので、手順は言わない。
fn wait_drive(
    cli: &Cli,
    cmd: &str,
    near: Option<&str>,
    want: &Want,
    asked: bool,
) -> Result<Drive, ExitCode> {
    let start = Instant::now();
    let deadline = start + want.wait;
    let mut countdown = crate::cmd_isp::Countdown::new(deadline);
    let (mut told, mut told_mount) = (asked, false);
    let mut unmounted: Option<Instant> = None;
    let mut mount: Option<(Instant, Result<(), String>)> = None;
    loop {
        match pick(uf2_drive::drives(), near, want.board_id) {
            Pick::Ready(d) => return Ok(d),
            Pick::Other(id) => {
                return Err(fail(
                    cli,
                    cmd,
                    ErrorKind::TargetAmbiguous,
                    format!(
                        "the UF2 drive at topology:{} is `{id}`, not `{}`",
                        near.unwrap_or_default(),
                        want.board_id.unwrap_or_default()
                    ),
                    Some("pick the board in the IDE's menu, or the right port"),
                ));
            }
            Pick::Several(names) => {
                return Err(fail_with_candidates(
                    cli,
                    cmd,
                    ErrorKind::DeviceAmbiguous,
                    format!(
                        "{} UF2 drives are connected: {}",
                        names.len(),
                        names.join(", ")
                    ),
                    Some(if cfg!(target_os = "linux") {
                        "name one with --device ch32rv-uf2://<bus>-<ports>"
                    } else {
                        "leave only the board to write connected"
                    }),
                    names.into_iter().map(Value::from).collect(),
                ));
            }
            Pick::Unmounted(name) => {
                let since = *unmounted.get_or_insert_with(Instant::now);
                told = true;
                if !told_mount && since.elapsed() > Duration::from_secs(1) {
                    told_mount = true;
                    if !cli.json {
                        eprintln!("the drive {name} is up; waiting for it to be mounted");
                    }
                }
                if mount.is_none() && since.elapsed() > MOUNT_AFTER {
                    mount = Some((Instant::now(), uf2_drive::mount(&name)));
                }
                // The desktop may have been faster than we were: a moment for it to show.
                if let Some((at, r)) = &mount
                    && at.elapsed() > Duration::from_secs(2)
                {
                    let why = r.as_ref().err().map_or(String::new(), |e| format!(": {e}"));
                    return Err(fail(
                        cli,
                        cmd,
                        ErrorKind::DeviceOpenFailed,
                        format!(
                            "the drive {name} came up but is not mounted as a UF2 bootloader's{why}"
                        ),
                        Some(&format!(
                            "mount it (`udisksctl mount -b {name}`, or as root with this user as its owner) and try again"
                        )),
                    ));
                }
            }
            Pick::Nothing => (unmounted, mount) = (None, None),
        }
        // en: A sketch not built for this bootloader goes into the factory ISP instead.
        // ja: この bootloader 向けでないスケッチは、代わりに工場の ISP に入る。
        if asked
            && let Some(t) = near
            && ch32rv_usb::enumerate()
                .unwrap_or_default()
                .iter()
                .any(|d| d.topology() == t && ch32rv_isp::ISP_IDS.contains(&(d.vid(), d.pid())))
        {
            return Err(fail(
                cli,
                cmd,
                ErrorKind::DeviceNotFound,
                format!(
                    "the sketch at topology:{t} went into the chip's factory ISP bootloader, not a UF2 one: it was not built for a board with a UF2 bootloader"
                ),
                Some(want.hint),
            ));
        }
        if !told && start.elapsed() > Duration::from_millis(300) {
            told = true;
            if !cli.json {
                eprintln!(
                    "waiting up to {} s for the board's UF2 drive: {}",
                    want.wait.as_secs(),
                    want.hint
                );
            }
        }
        if Instant::now() > deadline {
            let place = near.map_or(String::new(), |t| format!(" at topology:{t}"));
            return Err(fail(
                cli,
                cmd,
                ErrorKind::DeviceNotFound,
                format!(
                    "no UF2 bootloader's drive came up{place} within {} s",
                    want.wait.as_secs()
                ),
                Some(want.hint),
            ));
        }
        if !cli.json {
            countdown.tick();
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// en: Copy `uf2` onto the drive, on the medium chunk by chunk, the last block by itself: the
/// board restarts once it has it, with the directory entry still to be written, so an error there
/// is no failure and is returned apart (the caller sees whether the drive went). `Err` = bytes that
/// got there, and why. ja: ドライブに写す。chunk ごとに媒体まで書き、最後の 1 block は分ける。それを
/// 受けたボードは、フォルダーの記載が残ったまま再起動するので、そこのエラーは失敗とせず、分けて返す。
fn copy(
    path: &Path,
    uf2: &[u8],
    mut progress: impl FnMut(usize),
) -> Result<Option<std::io::Error>, (usize, std::io::Error)> {
    let mut f = std::fs::File::create(path).map_err(|e| (0, e))?;
    let mut put = |c: &[u8]| {
        f.write_all(c)?;
        match f.sync_data() {
            // The file system has no way to say it.
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::Unsupported | std::io::ErrorKind::InvalidInput
                ) =>
            {
                Ok(())
            }
            r => r,
        }
    };
    let (most, last) = uf2.split_at(uf2.len().saturating_sub(512));
    let mut done = 0;
    for c in most.chunks(CHUNK) {
        put(c).map_err(|e| (done, e))?;
        done += c.len();
        progress(done);
    }
    let end = put(last).err();
    progress(uf2.len());
    Ok(end)
}

/// What the board did after the last block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum After {
    /// The sketch's USB device is there.
    Running,
    /// It left the bootloader; nothing on USB tells more.
    Left,
    /// The bootloader is still there, or there again: a restart can be too quick for the OS to
    /// take the drive away (TinyUF2 with no sketch it can start).
    Bootloader,
}

fn after_write(drive: &Drive, before: Option<&UsbDeviceInfo>) -> After {
    let until = |secs| Instant::now() + Duration::from_secs(secs);
    let deadline = until(10);
    while drive.is_there() {
        if Instant::now() > deadline {
            return After::Bootloader;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let Some(b) = before else {
        return After::Left;
    };
    let is_boot =
        |d: &UsbDeviceInfo| (d.vid(), d.pid()) == (b.vid(), b.pid()) && d.has_mass_storage();
    let deadline = until(3);
    // en: The bootloader's device may still be listed for a moment after its drive is gone: only
    // one that stays (or comes back) counts. ja: ドライブが消えた直後は device がまだ見えることが
    // ある。居続ける(戻って来た)ものだけを数える。
    let mut boot_since: Option<Instant> = None;
    while Instant::now() < deadline {
        let now = ch32rv_usb::enumerate().unwrap_or_default();
        match now.iter().find(|d| d.topology() == b.topology()) {
            Some(d) if is_boot(d) => {
                let since = *boot_since.get_or_insert_with(Instant::now);
                if since.elapsed() > Duration::from_millis(1500) {
                    return After::Bootloader;
                }
            }
            Some(_) => return After::Running,
            None => boot_since = None,
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    After::Left
}

/// The image and how `boot uf2 flash` was told to write it.
pub struct Uf2Flash<'a> {
    pub file: &'a Path,
    pub format: ImageFormat,
    pub at: Option<&'a str>,
    pub family: Option<&'a str>,
    pub board_id: Option<&'a str>,
    pub device: Option<&'a str>,
    pub wait: u64,
    pub erase: EraseMode,
    pub entry_hint: Option<&'a str>,
}

/// `boot uf2 flash`.
pub fn uf2_flash(cli: &Cli, cmd: &'static str, a: &Uf2Flash) -> ExitCode {
    if let Some(c) = crate::cmd_boot::refuse_erase(cli, cmd, "a UF2 bootloader", a.erase) {
        return c;
    }
    // The image first: a wrong file stops before the board is asked for anything.
    let (input, family) =
        match parse_family(a.family).and_then(|f| Ok((read_input(a.file, a.format, a.at)?, f))) {
            Ok(x) => x,
            Err(r) => return r.fail(cli, cmd),
        };
    let (start, end) = input.span();
    if cli.dry_run {
        println!(
            "would write {} byte(s) from {start:#010x} as UF2 onto the bootloader's drive",
            end - start
        );
        return ExitCode::SUCCESS;
    }
    let want = Want {
        board_id: a.board_id.filter(|b| !b.is_empty()),
        // The waiting port: the user has only now started to bring the bootloader up.
        wait: match a.device.and_then(crate::cmd_isp::wait_for_boot) {
            Some(_) => Duration::from_secs(a.wait).max(crate::cmd_isp::BOOT_WAIT),
            None => Duration::from_secs(a.wait),
        },
        hint: a.entry_hint.filter(|h| !h.is_empty()).unwrap_or(ENTRY_HINT),
    };
    let drive = match resolve(cli, cmd, a.device).and_then(|found| match found {
        Found::Drive(near) => wait_drive(cli, cmd, near.as_deref(), &want, false),
        Found::App(dev, port) => {
            ask(cli, cmd, &dev, port.as_deref(), want.hint)?;
            let want = Want {
                wait: want.wait.max(Duration::from_secs(15)),
                ..want
            };
            wait_drive(cli, cmd, Some(&dev.topology()), &want, true)
        }
    }) {
        Ok(d) => d,
        Err(c) => return c,
    };
    let info = drive.info.clone().unwrap_or_default();
    let p = match plan(&input, family, &info, drive.takes()) {
        Ok(p) => p,
        Err(r) => return r.fail(cli, cmd),
    };
    let before = drive.topology.as_ref().and_then(|t| {
        ch32rv_usb::enumerate()
            .unwrap_or_default()
            .into_iter()
            .find(|d| d.topology() == *t)
    });
    let uf2 = input.image.to_uf2(p.family, p.base);
    let blocks = uf2.len() / 512;
    let say = !cli.json;
    if say {
        eprintln!(
            "{} at {}: writing {blocks} UF2 blocks from {start:#010x} ...",
            if info.model.is_empty() {
                "UF2 bootloader"
            } else {
                &info.model
            },
            drive.name
        );
    }
    let again = "the sketch may be partly written, the bootloader is not touched: write it again (if the board does not come up by itself, bring its UF2 bootloader up by hand)";
    let path = drive.root.clone().unwrap_or_default().join(FILE_NAME);
    let started = Instant::now();
    let mut quarter = 0;
    let end_error = match copy(&path, &uf2, |done| {
        let q = done * 4 / uf2.len();
        if say && q > quarter {
            quarter = q;
            eprintln!("  written {}%", q * 25);
        }
    }) {
        Ok(e) => e,
        Err((done, e)) => {
            return fail(
                cli,
                cmd,
                ErrorKind::TransferFailed,
                format!(
                    "writing {} failed after {} of {blocks} blocks: {e}",
                    path.display(),
                    done / 512
                ),
                Some(again),
            );
        }
    };
    let secs = started.elapsed().as_secs_f64();
    let usb = before
        .as_ref()
        .map(|d| format!("{:04x}:{:04x}", d.vid(), d.pid()));
    let running = match after_write(&drive, before.as_ref()) {
        After::Running => json!(true),
        After::Left => Value::Null,
        After::Bootloader => {
            return match end_error {
                Some(e) if drive.is_there() => fail(
                    cli,
                    cmd,
                    ErrorKind::TransferFailed,
                    format!("writing the last block failed: {e}"),
                    Some(again),
                ),
                _ => fail(
                    cli,
                    cmd,
                    ErrorKind::NotRunningAfterWrite,
                    format!(
                        "all {blocks} blocks were copied, but the board is in its UF2 bootloader: it did not take them all, or has no sketch it can start at {:#010x}",
                        CODE_FLASH_START + start
                    ),
                    Some("write it again; if it stays so, is the image for this board?"),
                ),
            };
        }
    };
    if cli.json {
        let mut env = ResultEnvelope::success(cmd);
        env.result = Some(json!({
            "flash": {
                "bytes": end - start,
                "blocks": blocks,
                "programmer": "uf2",
                "family": Value::Null,
                "uf2_family": format!("{:#010x}", p.family),
                "board_id": info.board_id,
                "model": info.model,
                "usb": usb,
                "address": format!("{start:#010x}"),
                // The bootloader erases the pages the blocks cover.
                "scope": "sector",
                "skipped": false,
                // Nothing is read back: the drive is gone with the restart.
                "verified": Value::Null,
                "running": running,
                "seconds": secs,
            }
        }));
        crate::print_envelope(&env)
    } else {
        println!(
            "wrote {blocks} blocks in {secs:.2} s; the bootloader took them all and restarted{}",
            if running == json!(true) {
                ", and the sketch runs"
            } else {
                ""
            }
        );
        ExitCode::SUCCESS
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use ch32rv_flash::Segment;
    use std::path::PathBuf;

    const X035: u32 = 0x699b_62ec;

    fn input(at: u32, len: usize) -> Input {
        Input {
            image: Image {
                segments: vec![Segment {
                    addr: CODE_FLASH_START + at,
                    data: vec![0x5a; len],
                }],
            },
            family: None,
            placed: true,
        }
    }

    fn info() -> Info {
        Info {
            model: "Seeed Studio XIAO CH32X035".into(),
            board_id: "Seeed-XIAO-CH32X035-v1.0".into(),
            flash_size: Some(0xf800),
        }
    }

    fn head(target: u32) -> Option<Uf2Head> {
        Some(Uf2Head {
            family: Some(X035),
            target,
        })
    }

    #[test]
    fn what_a_bootloader_takes() {
        let ok = |i: &Input, f, t| plan(i, f, &info(), t).unwrap();
        let no = |i: &Input, f, t| plan(i, f, &info(), t).unwrap_err();
        let sketch = input(0x4000, 0xb800);
        let p = ok(&sketch, None, head(0x4000));
        assert_eq!((p.family, p.base), (X035, 0));
        // One that counts from the memory map's address.
        assert_eq!(ok(&sketch, None, head(0x0800_4000)).base, CODE_FLASH_START);
        // Without CURRENT.UF2 the family must be named; the start cannot be checked.
        assert_eq!(no(&sketch, None, None).kind, ErrorKind::Usage);
        assert_eq!(ok(&sketch, Some(X035), None).family, X035);
        // Another chip's: named, or in the UF2 file.
        assert_eq!(
            no(&sketch, Some(0xe48b_ff56), head(0x4000)).kind,
            ErrorKind::TargetAmbiguous
        );
        let mut other = input(0x4000, 4);
        other.family = Some(0xe48b_ff56);
        assert_eq!(
            no(&other, None, head(0x4000)).kind,
            ErrorKind::TargetAmbiguous
        );
        // Linked at the start of flash (over the bootloader), and past the end.
        let r = no(&input(0, 4), None, head(0x4000));
        assert_eq!(r.kind, ErrorKind::CapabilityUnsupported);
        assert!(r.msg.contains("0x4000"), "{}", r.msg);
        let r = no(&input(0x4000, 0xb801), None, head(0x4000));
        assert!(r.msg.contains("past"), "{}", r.msg);
        // A bin: told the --at that would do.
        let mut bin = input(0, 4);
        bin.placed = false;
        let r = no(&bin, None, head(0x4000));
        assert_eq!(r.kind, ErrorKind::Usage);
        assert!(r.hint.unwrap().starts_with("--at 0x4000"));
        assert_eq!(no(&bin, Some(X035), None).kind, ErrorKind::Usage);
    }

    #[test]
    fn which_drive() {
        let drive = |t: Option<&str>, name: &str, board: Option<&str>| Drive {
            topology: t.map(str::to_owned),
            name: name.to_owned(),
            root: board.map(|_| PathBuf::from("/m")),
            info: board.map(|b| Info {
                board_id: b.to_owned(),
                ..Info::default()
            }),
            says_uf2: false,
        };
        let xiao = || drive(Some("3-1"), "/dev/sda", Some("xiao"));
        let pico = || drive(Some("3-2"), "/dev/sdb", Some("RPI-RP2"));
        let bare = || drive(Some("3-3"), "/dev/sdc", None);
        let all = || vec![xiao(), pico(), bare()];
        assert_eq!(pick(all(), Some("3-1"), None), Pick::Ready(xiao()));
        assert_eq!(pick(all(), None, Some("XIAO")), Pick::Ready(xiao()));
        assert!(matches!(pick(all(), None, None), Pick::Several(v) if v.len() == 2));
        assert_eq!(
            pick(all(), Some("3-2"), Some("xiao")),
            Pick::Other("RPI-RP2".into())
        );
        // Not mounted: at the position named, or one that says UF2 itself.
        assert_eq!(
            pick(all(), Some("3-3"), None),
            Pick::Unmounted("/dev/sdc".into())
        );
        assert_eq!(pick(vec![bare()], None, None), Pick::Nothing);
        let says = Drive {
            says_uf2: true,
            ..bare()
        };
        assert_eq!(
            pick(vec![says], None, None),
            Pick::Unmounted("/dev/sdc".into())
        );
        assert_eq!(pick(all(), Some("3-9"), None), Pick::Nothing);
        assert_eq!(pick(all(), None, Some("else")), Pick::Nothing);
        // A drive whose position is not known: the one of the board, or two.
        let win = |n| drive(None, n, Some("xiao"));
        assert_eq!(
            pick(vec![win("E:")], Some("1-2"), Some("xiao")),
            Pick::Ready(win("E:"))
        );
        assert_eq!(
            pick(vec![win("E:"), win("F:")], Some("1-2"), None),
            Pick::Several(vec!["E:".into(), "F:".into()])
        );
        assert_eq!(
            pick(vec![win("E:")], Some("1-2"), Some("pico")),
            Pick::Nothing
        );
    }

    #[test]
    fn copied_whole() {
        let dir = std::env::temp_dir().join(format!("ch32rv-uf2-copy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let uf2 = input(0x4000, 20_000).image.to_uf2(X035, 0);
        let mut seen = Vec::new();
        let path = dir.join(FILE_NAME);
        assert!(copy(&path, &uf2, |n| seen.push(n)).unwrap().is_none());
        assert_eq!(std::fs::read(&path).unwrap(), uf2);
        assert_eq!(seen.last(), Some(&uf2.len()));
        assert!(seen.len() > 2);
        assert_eq!(copy(&dir.join("no/such"), &uf2, |_| ()).unwrap_err().0, 0);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
