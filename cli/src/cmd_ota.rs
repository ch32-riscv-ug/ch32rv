//! en: `ota`: uploads over the network to a running sketch that takes its own replacement - the
//! ArduinoCore-CH32RV UDP protocol (`ch32rv_boot::ota_udp`, `ch32rv-ota://`) and arduino-esp32's
//! espota (`ch32rv_boot::espota`, `espota://`). The address picks the protocol, so an IDE recipe
//! passes the port the user chose.
//! ja: `ota`。走っているスケッチへのネットワーク越しの書き込み。方式は住所の種類で決まる
//! (`ch32rv-ota://` = コアの UDP 方式、`espota://` = arduino-esp32 の espota)。

use std::net::{SocketAddr, ToSocketAddrs};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use ch32rv_boot::espota::{self, EspotaError};
use ch32rv_boot::ota_udp::{self, After, Board, OtaError, State};
use ch32rv_contract::event::Event;
use ch32rv_contract::policy::{EraseMode, ImageFormat};
use ch32rv_contract::progress::ProgressSink as _;
use ch32rv_contract::{ErrorKind, ResultEnvelope};
use serde_json::{Value, json};

use crate::args::Cli;
use crate::cmd_probe::fail;

pub(crate) const OTA_SCHEME: &str = "ch32rv-ota://";
pub(crate) const ESPOTA_SCHEME: &str = "espota://";

/// How long a discovery round listens: a board on the local network answers in milliseconds.
const PORTS_WAIT: Duration = Duration::from_millis(300);

/// The old sketch may answer until it restarts, 300 ms after the upload.
const RESTARTED: Duration = Duration::from_secs(2);
/// How long the new sketch has to come up on the network: the copy in flash, the start, the link
/// and DHCP (7 to 19 s), or the loader to put the one before back (up to 26 s for 105 KB on a
/// CH32V203RB, whose limit is 127 KB; 2026-12-24).
const COMES_UP: Duration = Duration::from_secs(60);

fn state_name(s: State) -> String {
    match s {
        State::Confirmed => "confirmed".into(),
        State::Trial => "trial".into(),
        State::Unrecorded => "unrecorded".into(),
        State::Other(n) => format!("other-{n}"),
    }
}

/// Where the broadcast goes instead (a test's responder; outside the contract).
fn target() -> Option<SocketAddr> {
    std::env::var("CH32RV_OTA_TARGET").ok()?.parse().ok()
}

fn address(b: &Board) -> String {
    match b.addr.port() {
        ota_udp::DEFAULT_PORT => format!("{OTA_SCHEME}{}", b.addr.ip()),
        p => format!("{OTA_SCHEME}{}:{p}", b.addr.ip()),
    }
}

/// en: The IDE's ports for the boards on the network that take the UDP upload (an espota board
/// is listed by the IDE's own mDNS discovery). ja: UDP で書けるネットワーク上のボードの port。
pub(crate) fn ota_ports() -> Vec<Value> {
    ota_udp::find(ota_udp::DEFAULT_PORT, target(), PORTS_WAIT)
        .iter()
        .map(|b| {
            json!({
                "address": address(b),
                "label": format!("{} at {}", b.name, b.addr.ip()),
                "protocol": "ch32rv-ota",
                "protocolLabel": "CH32RV network upload (UDP)",
                "hardwareId": b.addr.to_string(),
                "properties": {
                    "name": b.name,
                    "series": b.series,
                    "chip": b.part,
                    "auth": if b.password { "yes" } else { "no" },
                    "capacity": b.capacity.to_string(),
                },
            })
        })
        .collect()
}

/// `ota list`.
pub fn list(cli: &Cli, port: u16, wait: u64) -> ExitCode {
    let boards = ota_udp::find(port, target(), Duration::from_millis(wait));
    if cli.json {
        let mut env = ResultEnvelope::success("ota.list");
        env.result = Some(json!({
            "boards": boards.iter().map(|b| json!({
                "address": address(b),
                "name": b.name,
                "series": b.series,
                "sku": b.part,
                "password": b.password,
                "capacity": b.capacity,
                "sketch_limit": b.limit,
                "sketch_bytes": b.running.map(|r| r.len),
                "sketch_crc32": b.running.map(|r| format!("0x{:08x}", r.crc)),
                "state": b.running.map(|r| state_name(r.state)),
                "can_rollback": b.running.map(|r| r.can_rollback),
            })).collect::<Vec<_>>(),
        }));
        return crate::print_envelope(&env);
    }
    if boards.is_empty() {
        println!("no board answered (an espota:// board does not answer this search)");
    }
    for b in &boards {
        println!(
            "{:<32} {}  {}  up to {} KiB{}",
            address(b),
            b.name,
            b.part,
            b.capacity / 1024,
            if b.password { "  password" } else { "" }
        );
    }
    ExitCode::SUCCESS
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Way {
    Udp,
    Espota,
}

/// The protocol and `<host>:<port>` of a `--device`.
fn parse_device(sel: &str) -> Result<(Way, String), String> {
    let (way, rest) = if let Some(r) = sel.strip_prefix(OTA_SCHEME) {
        (Way::Udp, r)
    } else if let Some(r) = sel.strip_prefix(ESPOTA_SCHEME) {
        (Way::Espota, r)
    } else if sel.contains('/') {
        return Err(format!("--device `{sel}` is not a board on the network"));
    } else {
        (Way::Udp, sel)
    };
    let default = match way {
        Way::Udp => ota_udp::DEFAULT_PORT,
        Way::Espota => espota::DEFAULT_PORT,
    };
    // A bare IPv6 address holds colons and no port; `[address]:port` has both.
    let bare_v6 = rest.parse::<std::net::Ipv6Addr>().is_ok();
    let at = if bare_v6 {
        format!("[{rest}]:{default}")
    } else {
        match rest.rsplit_once(':') {
            Some((h, p)) if !h.is_empty() && p.parse::<u16>().is_ok_and(|p| p != 0) => {
                rest.to_owned()
            }
            None if !rest.is_empty() => format!("{rest}:{default}"),
            Some(_) if rest.starts_with('[') && rest.ends_with(']') => format!("{rest}:{default}"),
            _ => return Err(format!("--device `{sel}` is not <host>[:port]")),
        }
    };
    Ok((way, at))
}

/// en: `--chip`, or what the image says, against what the board says it is, as the other routes
/// check a chip id: a part number by [`ch32rv_target::Db::match_part`], a family or series its own.
/// ja: `--chip` か像の対象と、ボードの言う型番の照合。
fn chip_match(
    db: &ch32rv_target::Db,
    want: &str,
    series: &str,
    part: &str,
) -> ch32rv_target::ChipMatch {
    use ch32rv_target::ChipMatch;
    if [series, part].iter().any(|n| n.eq_ignore_ascii_case(want)) {
        return ChipMatch::Same;
    }
    if let Some(m) = db.match_part(want, part) {
        return m;
    }
    let known = |n: &str| db.skus().iter().find(|s| s.sku.eq_ignore_ascii_case(n));
    let agrees = match known(part) {
        Some(h) => h.family.eq_ignore_ascii_case(want) || h.series.eq_ignore_ascii_case(want),
        // A part number against a part the DB does not have: nothing says they are the same. A
        // sketch built for any part of its series (`ANY`) is checked by the series.
        None if known(want).is_some() && !part.eq_ignore_ascii_case("ANY") => false,
        None => {
            let named = db.families_for_chip_name(want);
            db.families_for_chip_name(series)
                .iter()
                .any(|f| named.contains(f))
        }
    };
    if agrees {
        ChipMatch::Same
    } else {
        ChipMatch::Other {
            want: want.to_owned(),
            found: format!("{series}/{part}"),
            why: String::new(),
        }
    }
}

/// The image laid flat from the first byte of code flash, gaps 0xff.
fn flat_image(image: &ch32rv_flash::Image) -> Result<Vec<u8>, String> {
    const BASE: u32 = ch32rv_flash::CODE_FLASH_START;
    let lo = image.segments.iter().map(|s| s.addr).min();
    let end = image
        .segments
        .iter()
        .map(|s| u64::from(s.addr) + s.data.len() as u64)
        .max()
        .unwrap_or(0);
    match lo {
        Some(BASE) if end > u64::from(BASE) => {}
        Some(lo) if lo != BASE => {
            return Err(format!(
                "the image starts at {lo:#010x}; the sketch takes one for the start of code flash ({BASE:#010x})"
            ));
        }
        _ => return Err("the image is empty".to_owned()),
    }
    let len = end - u64::from(BASE);
    if len > 16 << 20 {
        return Err("the image does not lie in code flash".to_owned());
    }
    let mut flat = vec![0xffu8; len as usize];
    for s in &image.segments {
        let o = (s.addr - BASE) as usize;
        flat[o..o + s.data.len()].copy_from_slice(&s.data);
    }
    Ok(flat)
}

const PASSWORD_HINT: &str = "give the sketch's upload password with --password, or in CH32RV_OTA_PASSWORD (flash --probe takes only the latter)";
const KEPT: &str = "the board keeps running its old sketch; send it again";

fn udp_fail(cli: &Cli, cmd: &str, e: OtaError) -> ExitCode {
    let (kind, hint) = match &e {
        OtaError::NoBoard(_) => (
            ErrorKind::DeviceNotFound,
            "is the board on this network, with a sketch that takes the UDP upload? `ota list` shows those that answer; an espota sketch is written with --device espota://<host>",
        ),
        OtaError::Io(_) => (ErrorKind::DeviceOpenFailed, "check this host's network"),
        OtaError::NeedPassword | OtaError::WrongPassword => (ErrorKind::AuthFailed, PASSWORD_HINT),
        OtaError::BadImage => (ErrorKind::VerifyMismatch, KEPT),
        OtaError::Silent(_) => (ErrorKind::TransportTimeout, KEPT),
        OtaError::Unconfirmed => (
            ErrorKind::TransportTimeout,
            "it may have installed the image and restarted: look at what it runs, or send it again",
        ),
        OtaError::Refused { step: "DATA", .. } => (
            ErrorKind::TransferFailed,
            "the board restarted, or another host began an upload to it: send it again",
        ),
        _ => (ErrorKind::TransferFailed, KEPT),
    };
    fail(cli, cmd, kind, e.to_string(), Some(hint))
}

fn espota_fail(cli: &Cli, cmd: &str, e: EspotaError) -> ExitCode {
    let (kind, hint) = match &e {
        EspotaError::NoBoard(_) => (
            ErrorKind::DeviceNotFound,
            "is the board on this network, with a sketch that takes an espota upload? One that takes the UDP upload is written with --device ch32rv-ota://<host>",
        ),
        EspotaError::Io(_) => (ErrorKind::DeviceOpenFailed, "check this host's network"),
        EspotaError::Listen(..) => (
            ErrorKind::DeviceOpenFailed,
            "another program may use the port: choose another --host-port",
        ),
        EspotaError::NeedPassword | EspotaError::WrongPassword(_) => {
            (ErrorKind::AuthFailed, PASSWORD_HINT)
        }
        EspotaError::OldAuth => (
            ErrorKind::CapabilityUnsupported,
            "use that board's own espota.py",
        ),
        EspotaError::NoConnection(_) => (
            ErrorKind::TransportTimeout,
            "the image may be larger than the board's free flash, or this host's firewall stops the connection (--host-port fixes the port to open)",
        ),
        EspotaError::Broken { .. } => (ErrorKind::TransferFailed, KEPT),
        EspotaError::Reported(t) if t.to_ascii_lowercase().contains("md5") => {
            (ErrorKind::VerifyMismatch, KEPT)
        }
        _ => (ErrorKind::TransferFailed, KEPT),
    };
    fail(cli, cmd, kind, e.to_string(), Some(hint))
}

/// `ota flash`.
#[allow(clippy::too_many_arguments)]
pub fn flash(
    cli: &Cli,
    cmd: &'static str,
    file: &std::path::Path,
    format: ImageFormat,
    device: &str,
    password: Option<&str>,
    host_port: u16,
    erase: EraseMode,
) -> ExitCode {
    let usage = |m: String| fail(cli, cmd, ErrorKind::Usage, m, None);
    let writer = "a network upload, which the sketch that runs writes,";
    if let Some(c) = crate::cmd_boot::refuse_erase(cli, cmd, writer, erase) {
        return c;
    }
    // An IDE recipe passes its password field as it is: empty means none.
    let password = password.filter(|p| !p.is_empty());
    let (way, at) = match parse_device(device) {
        Ok(x) => x,
        Err(m) => return usage(m),
    };
    if way == Way::Udp && host_port != 0 {
        return usage("--host-port is for an espota:// board; the UDP upload needs none".into());
    }
    let bytes = match std::fs::read(file) {
        Ok(b) => b,
        Err(e) => return usage(format!("cannot read {}: {e}", file.display())),
    };
    let image =
        crate::cmd_flash::parse_image(&bytes, format, file, None, ch32rv_flash::CODE_FLASH_START)
            .map_err(|e| e.to_string())
            .and_then(|i| flat_image(&i));
    let image = match image {
        Ok(i) => i,
        Err(m) => return usage(m),
    };
    let addr = match at.to_socket_addrs().map(|a| {
        let a: Vec<SocketAddr> = a.collect();
        a.iter().find(|a| a.is_ipv4()).or(a.first()).copied()
    }) {
        Ok(Some(a)) => a,
        r => {
            let why = r.err().map(|e| format!(": {e}")).unwrap_or_default();
            return fail(
                cli,
                cmd,
                ErrorKind::DeviceNotFound,
                format!("cannot resolve {at}{why}"),
                None,
            );
        }
    };

    let built_for = crate::session::IMAGE_CHIP.get().map(String::as_str);
    let mut board = None;
    let mut client = None;
    // The board runs this very sketch.
    let mut same = false;
    if way == Way::Udp {
        let mut c = match ota_udp::Client::open(addr) {
            Ok(c) => c,
            Err(e) => return udp_fail(cli, cmd, e),
        };
        let b = match c.hello() {
            Ok(b) => b,
            Err(e) => return udp_fail(cli, cmd, e),
        };
        if !cli.json {
            eprintln!(
                "{} at {addr}: {}, up to {} bytes",
                b.name, b.part, b.capacity
            );
        }
        use crate::session::Says;
        for (says, want, hint) in [
            (
                Says::Chip,
                cli.chip.as_deref(),
                "pass the correct --chip, or omit it",
            ),
            (Says::Image, built_for, crate::session::IMAGE_CHIP_HINT),
        ] {
            let Some(want) = want else { continue };
            let m = match crate::cmd_db::db_for(cli) {
                Ok(db) => chip_match(&db, want, &b.series, &b.part),
                Err(e) => return usage(e.to_string()),
            };
            if let Err(m) = crate::session::settle(
                says,
                m,
                "the board's",
                &format!(
                    " (what its running sketch, at {addr}, is built for; the chip itself was not read)"
                ),
            ) {
                return fail(cli, cmd, ErrorKind::TargetAmbiguous, m, Some(hint));
            }
        }
        if cli.chip.is_none() && built_for.is_none() && !cli.allow_other_chip {
            crate::warn(
                "image-chip-unknown",
                format!(
                    "nothing says which chip this image is built for (only a build of a recent ArduinoCore-CH32RV does), and there is no --chip: check that it is for the board's {}; one built for another chip leaves the board unable to start",
                    b.part
                ),
            );
        }
        if image.len() as u64 > u64::from(b.capacity) {
            return fail(
                cli,
                cmd,
                ErrorKind::CapabilityUnsupported,
                format!(
                    "the image is {} bytes; the board's free flash takes {}",
                    image.len(),
                    b.capacity
                ),
                Some("the running sketch and its replacement must fit in flash together"),
            );
        }
        if b.start != 0 && image.len() as u64 <= u64::from(b.start) {
            return fail(
                cli,
                cmd,
                ErrorKind::CapabilityUnsupported,
                format!(
                    "the image is {} bytes; one for this board begins with a loader of {} bytes, and the sketch follows it",
                    image.len(),
                    b.start
                ),
                Some("build the sketch with Tools > Remote Update on, as the one on the board"),
            );
        }
        if let Some(limit) = b.limit
            && image.len() as u64 - u64::from(b.start) > u64::from(limit)
        {
            return fail(
                cli,
                cmd,
                ErrorKind::CapabilityUnsupported,
                format!(
                    "the sketch is {} bytes; the board takes {limit}",
                    image.len() as u64 - u64::from(b.start)
                ),
                Some("the running sketch, its replacement and the one before share the flash"),
            );
        }
        same = b.runs(&image);
        if !same && b.password && password.is_none() {
            return udp_fail(cli, cmd, OtaError::NeedPassword);
        }
        board = Some(b);
        client = Some(c);
    } else {
        let image = match built_for {
            Some(c) => format!("; the image is built for {c}"),
            None => String::new(),
        };
        crate::warn(
            "chip-unchecked",
            format!("espota does not say which chip the board has: nothing was checked{image}"),
        );
    }
    if cli.dry_run {
        if same {
            println!("the board at {addr} already runs this sketch: would send nothing");
        } else {
            println!("would send {} bytes to {addr}", image.len());
        }
        return ExitCode::SUCCESS;
    }

    let sink = crate::progress::sink(cli);
    let total = image.len() as u64;
    sink.event(&Event::Phase {
        name: "program".into(),
        total: Some(total),
    });
    let mut progress = |done: usize| {
        sink.event(&Event::Progress {
            phase: "program".into(),
            done: done as u64,
            total: Some(total),
        });
    };
    let started = Instant::now();
    if same {
        progress(image.len());
    } else if let Some(c) = client.as_mut() {
        if let Err(e) = c.upload(&image, password, &mut progress) {
            return udp_fail(cli, cmd, e);
        }
    } else if let Err(e) = espota::upload(addr, &image, password, host_port, &mut progress) {
        return espota_fail(cli, cmd, e);
    }
    let secs = started.elapsed().as_secs_f64();
    let resent = client.as_ref().map(ota_udp::Client::resent);
    if !cli.json {
        if let Some(n) = resent.filter(|n| *n > 0) {
            eprintln!("{n} request(s) got no answer and were sent again");
        }
        if same {
            println!("the board at {addr} already runs this sketch: nothing sent");
        } else {
            println!(
                "sent {} bytes to {addr} in {secs:.2} s; the board checked them and restarts into the new sketch",
                image.len()
            );
        }
    }
    // en: A board that says what it runs is asked again once it has restarted: the new sketch may
    // not start, or the loader may put the one before back.
    // ja: 走っているスケッチを答えるボードには、再起動の後にもう一度聞く(起動しない、巻き戻る)。
    let mut running = same.then_some(true);
    let asked = !same && board.as_ref().is_some_and(|b| b.running.is_some());
    if let (false, Some(c), Some(b)) = (same, client.as_mut(), board.as_mut())
        && asked
    {
        match c.after(&image, RESTARTED, COMES_UP) {
            After::New(now) => {
                running = Some(true);
                *b = now;
            }
            After::Old(now) => {
                let what = now.running.map_or_else(String::new, |r| {
                    format!(" ({} bytes, CRC {:#010x})", r.len, r.crc)
                });
                return fail(
                    cli,
                    cmd,
                    ErrorKind::NotRunningAfterWrite,
                    format!(
                        "the board took the image, but after its restart it runs another sketch{what}"
                    ),
                    Some(
                        "the new sketch did not start, or the loader put the one before back: look at what the new sketch does at its start",
                    ),
                );
            }
            // Its address may have changed, or it takes no uploads, or its core is older.
            After::Unknown => b.running = None,
        }
    }
    let now = board.as_ref().and_then(|b| b.running);
    if !cli.json {
        match (same, running, now.map(|r| r.state)) {
            (true, ..) => {}
            (_, Some(true), Some(State::Trial)) => println!(
                "the new sketch runs, on trial: the board goes back to the one before unless it confirms itself"
            ),
            (_, Some(true), _) => println!("the new sketch runs"),
            _ if asked => eprintln!(
                "the board did not answer again, or did not say what it runs: not known whether the new sketch does"
            ),
            _ => {}
        }
        return ExitCode::SUCCESS;
    }
    let family = board.as_ref().and_then(|b| {
        let db = ch32rv_target::Db::builtin();
        [&b.part, &b.series]
            .iter()
            .find_map(|n| db.families_for_chip_name(n).into_iter().next())
    });
    let mut env = ResultEnvelope::success(cmd);
    env.result = Some(json!({
        "flash": {
            "bytes": image.len(),
            "programmer": match way { Way::Udp => "ota-udp", Way::Espota => "espota" },
            "family": family,
            "sku": board.as_ref().map(|b| b.part.as_str()).filter(|p| !p.is_empty()),
            "device": addr.to_string(),
            "skipped": same,
            // Put in the free flash, then copied over the old sketch at the restart.
            "scope": if same { "none" } else { "staged" },
            // By the board, against the hash sent (nothing is read back here).
            "verified": true,
            "running": running,
            "state": now.map(|r| state_name(r.state)),
            "can_rollback": now.map(|r| r.can_rollback),
            "seconds": secs,
            "resent": resent,
        }
    }));
    crate::print_envelope(&env)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use ch32rv_flash::{Image, Segment};

    #[test]
    fn devices() {
        let ok = |s: &str| parse_device(s).unwrap();
        assert_eq!(ok("192.0.2.1"), (Way::Udp, "192.0.2.1:3232".into()));
        assert_eq!(
            ok("ch32rv-ota://192.0.2.1:99"),
            (Way::Udp, "192.0.2.1:99".into())
        );
        assert_eq!(
            ok("espota://board.local"),
            (Way::Espota, "board.local:3232".into())
        );
        assert_eq!(ok("espota://fe80::1").1, "[fe80::1]:3232");
        assert_eq!(ok("espota://[fe80::1]").1, "[fe80::1]:3232");
        assert_eq!(ok("espota://[fe80::1]:5").1, "[fe80::1]:5");
        for bad in [
            "",
            "ch32rv-ota://",
            "192.0.2.1:x",
            "192.0.2.1:0",
            "/dev/ttyACM0",
            "oep://x",
        ] {
            assert!(parse_device(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn chips() {
        let db = ch32rv_target::Db::builtin();
        use ch32rv_target::ChipMatch;
        let agrees = |want: &str, series: &str, part: &str| {
            chip_match(&db, want, series, part) == ChipMatch::Same
        };
        let at = |want: &str| agrees(want, "CH32V203", "CH32V203C8T6");
        assert!(at("CH32V203C8T6") && at("ch32v203") && at("CH32V20x") && at("CH32V20X"));
        assert!(!at("CH32V307") && !at("CH32V307VCT6") && !at("CH32V203RBT6"));
        // Another part of the series: near when it has the room.
        let near = |want: &str, part: &str| {
            matches!(
                chip_match(&db, want, "CH32V203", part),
                ChipMatch::Near { .. }
            )
        };
        assert!(near("CH32V203C6T6", "CH32V203C8T6") && !near("CH32V203C8T6", "CH32V203C6T6"));
        // The board names its part, so one with no known device id differs too.
        assert!(near("CH32V203F6P6", "CH32V203C8T6"));
        // A part the DB does not know is checked by its series.
        assert!(agrees("CH32V203", "CH32V203", "CH32V203ZZZZ"));
        assert!(!agrees("CH32V307", "CH32V203", "CH32V203ZZZZ"));
        assert!(!agrees("CH32V203C8T6", "CH32V203", "CH32V203ZZZZ"));
        // Built for any part of the series: a part number is checked by its series.
        assert!(agrees("CH32V203C8T6", "CH32V203", "ANY"));
        assert!(!agrees("CH32V307VCT6", "CH32V203", "ANY"));
    }

    #[test]
    fn images() {
        let img = |segs: &[(u32, usize)]| Image {
            segments: segs
                .iter()
                .map(|&(addr, n)| Segment {
                    addr,
                    data: vec![0x5a; n],
                })
                .collect(),
        };
        let f = flat_image(&img(&[(0x0800_0010, 4), (0x0800_0000, 4)])).unwrap();
        assert_eq!((f.len(), f[4], f[0x10]), (0x14, 0xff, 0x5a));
        assert!(flat_image(&img(&[(0x0809_e000, 4)])).is_err());
        assert!(flat_image(&img(&[])).is_err());
    }
}
