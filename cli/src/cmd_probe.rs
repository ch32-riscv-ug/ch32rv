//! en: `probe list` / `probe info` (docs/cli.ja.md §4.2), plus probe selection helpers shared
//! with other commands. Read-only against the probe: only GetProbeInfo is issued here; no
//! target attach, no reset, no power control.
//! ja: `probe list` / `probe info` と、他 command と共有する probe 選択ヘルパー。
//! probe への読み取りのみ(GetProbeInfo だけを発行し、attach・reset・電源制御は行わない)。

use std::process::ExitCode;
use std::time::Duration;

use ch32rv_contract::{
    ErrorKind, FirmwareVersion, ProbeMode, ProbeReport, ResultEnvelope, Warning,
};
use ch32rv_usb::{ResolveError, Selector, UsbDeviceInfo, UsbError};
use ch32rv_wchlink::{self as wchlink, WchLink, known_bad_firmware};

use crate::args::Cli;
use crate::parse;
use crate::session::{Session, SessionError};

/// A WCH device relevant to `probe` commands, with its mode derived from VID:PID.
#[derive(Clone)]
pub(crate) struct Entry {
    pub(crate) dev: UsbDeviceInfo,
    pub(crate) mode: ProbeMode,
}

impl Entry {
    /// The key of this probe's [`ch32rv_usb::DeviceLock`]: its serial, or its place on the bus.
    pub(crate) fn lock_key(&self) -> String {
        self.dev
            .serial()
            .map(str::to_owned)
            .unwrap_or_else(|| self.dev.topology())
    }
}

pub(crate) fn wch_devices() -> Result<Vec<Entry>, UsbError> {
    let devs = ch32rv_usb::enumerate()?;
    Ok(devs
        .into_iter()
        .filter_map(|dev| {
            let mode = match (dev.vid(), dev.pid()) {
                (wchlink::VID_WCH, wchlink::PID_LINK_RISCV | wchlink::PID_LINK_RISCV2) => {
                    ProbeMode::Riscv
                }
                (wchlink::VID_WCH, wchlink::PID_LINK_DAP) => ProbeMode::Dap,
                (wchlink::VID_IAP, wchlink::PID_IAP) => ProbeMode::Iap,
                _ => return None,
            };
            Some(Entry { dev, mode })
        })
        .collect())
}

/// en: What to try when a command that needs a RISC-V-mode probe found one in another mode.
/// 4348:55e0 is both a WCH-Link's updater (IAP) and a chip's own USB bootloader (ISP).
/// ja: RISC-V mode が要るコマンドが別 mode の probe を見つけたときの次の手。4348:55e0 は WCH-Link の
/// updater(IAP)でもチップ自身の USB bootloader(ISP)でもある。
pub(crate) fn riscv_mode_hint(mode: ProbeMode) -> Option<&'static str> {
    match mode {
        ProbeMode::Dap => Some("switch it with `ch32rv probe mode set riscv` (WCH-LinkE)"),
        ProbeMode::Iap => Some(
            "4348:55e0 is a WCH-Link's updater or a chip's own USB bootloader: \
             `ch32rv probe firmware exit-iap` returns a WCH-LinkE to its firmware, \
             `ch32rv isp flash` writes a chip in its bootloader",
        ),
        _ => None,
    }
}

pub(crate) fn mode_str(mode: ProbeMode) -> &'static str {
    match mode {
        ProbeMode::Riscv => "riscv",
        ProbeMode::Dap => "dap",
        ProbeMode::Iap => "iap",
        ProbeMode::Isp => "isp",
        ProbeMode::Unknown => "unknown",
    }
}

/// en: Resolve --probe (env/config aliases included) to exactly one WCH device, fail-closed.
/// Shared by every probe-routed command.
/// ja: --probe(env・設定別名込み)を fail-closed にちょうど 1 台へ解決する。
/// probe 経路の全 command が共用する。
pub(crate) fn select_entry(cli: &Cli, cmd: &str) -> Result<Entry, ExitCode> {
    let mut entries = wch_devices().map_err(|e| {
        fail(
            cli,
            cmd,
            ErrorKind::DeviceOpenFailed,
            e.to_string(),
            Some("USB enumeration failed; check permissions/udev (`ch32rv doctor`)"),
        )
    })?;
    let selector = parse_selector(cli, cmd)?;
    let idx = match ch32rv_usb::resolve(selector.as_ref(), entries.iter().map(|e| &e.dev)) {
        Ok(i) => i,
        Err(ResolveError::NotFound) => {
            return Err(fail(
                cli,
                cmd,
                ErrorKind::DeviceNotFound,
                match cli.probe.as_deref() {
                    Some(raw) => format!("no connected probe matches --probe {raw}"),
                    None => "no WCH-Link is connected".to_owned(),
                },
                Some(if cli.probe.is_some() {
                    "run `ch32rv probe list` to see the connected probes and their addresses"
                } else {
                    "check the probe's USB cable; `ch32rv probe list` shows what ch32rv sees"
                }),
            ));
        }
        Err(ResolveError::Ambiguous(indices)) => {
            let candidates: Vec<serde_json::Value> = indices
                .iter()
                .filter_map(|&i| entries.get(i))
                .map(|e| {
                    let address = match e.dev.serial() {
                        Some(sn) => format!("wchlink://{sn}"),
                        None => format!("wchlink://usb-{}", e.dev.topology()),
                    };
                    serde_json::json!({
                        "address": address,
                        "usb": e.dev.usb_id(),
                        "serial": e.dev.serial(),
                        "topology": e.dev.topology(),
                        "mode": mode_str(e.mode),
                    })
                })
                .collect();
            return Err(fail_with_candidates(
                cli,
                cmd,
                ErrorKind::DeviceAmbiguous,
                match cli.probe.as_deref() {
                    Some(raw) => format!("{} probes match --probe {raw}", candidates.len()),
                    None => format!(
                        "{} probes are connected and no --probe names one",
                        candidates.len()
                    ),
                },
                Some(
                    "select one with --probe <address> (a candidate's first field, as `probe list` shows it)",
                ),
                candidates,
            ));
        }
        Err(ResolveError::UnresolvedName(n)) => {
            return Err(fail(
                cli,
                cmd,
                ErrorKind::Usage,
                format!("alias `{n}` not found in ch32rv.toml / ~/.config/ch32rv/config.toml"),
                None,
            ));
        }
    };
    Ok(entries.swap_remove(idx))
}

/// en: Probe report from enumeration data alone (no device I/O).
/// ja: 列挙情報だけで作る probe report(device I/O なし)。
pub(crate) fn base_report(entry: &Entry) -> ProbeReport {
    ProbeReport {
        model: match entry.mode {
            ProbeMode::Dap => "WCH-Link (DAP mode)".to_owned(),
            ProbeMode::Iap => "WCH-Link (IAP mode) or WCH factory ISP device".to_owned(),
            _ => entry.dev.product().unwrap_or("WCH-Link").to_owned(),
        },
        variant: None,
        serial: entry.dev.serial().map(str::to_owned),
        usb: Some(entry.dev.usb_id()),
        topology: Some(entry.dev.topology()),
        mode: Some(entry.mode),
        firmware: None,
        ports: entry.dev.serial_ports(),
    }
}

/// en: Merge a GetProbeInfo result into a report, attaching contract warnings.
/// ja: GetProbeInfo の結果を report へ反映し、契約上の warning を付ける。
pub(crate) fn apply_probe_info(
    report: &mut ProbeReport,
    info: &wchlink::ProbeInfo,
    warnings: &mut Vec<Warning>,
) {
    let mut fw = FirmwareVersion::from_major_minor(info.fw_major, info.fw_minor);
    fw.mode = info.fw_mode.map(|m| m.as_str().to_owned());
    if let Some(msg) = known_bad_firmware(info.variant, info.fw_mode, info.fw_major, info.fw_minor)
    {
        fw.known_bad = Some(true);
        warnings.push(Warning {
            code: "fw-known-bad".to_owned(),
            msg,
        });
    } else {
        fw.known_bad = Some(false);
    }
    let model = info.variant.name();
    if model.contains("unknown variant") {
        warnings.push(Warning {
            code: "probe-variant-unknown".to_owned(),
            msg: format!("unrecognized probe variant: {model}"),
        });
    }
    report.model = model;
    report.variant = Some(info.variant.id());
    report.firmware = Some(fw);
}

pub(crate) fn report_for(entry: &Entry) -> (ProbeReport, Vec<Warning>, Option<String>) {
    let mut report = base_report(entry);
    let mut warnings = Vec::new();
    let mut error = None;
    if entry.mode == ProbeMode::Riscv {
        let queried = WchLink::open(&entry.dev).and_then(|mut link| link.probe_info());
        match queried {
            Ok(info) => apply_probe_info(&mut report, &info, &mut warnings),
            Err(e) => error = Some(e.to_string()),
        }
    }
    (report, warnings, error)
}

/// en: Like [`report_for`] but with the open retry from docs/cli.ja.md §3.7 (3 attempts,
/// 1 s apart; permission errors are not retried).
/// ja: [`report_for`] + open 再試行(1 秒間隔 3 回。権限エラーは再試行しない)。
pub(crate) fn report_with_retry(entry: &Entry) -> (ProbeReport, Vec<Warning>, Option<String>) {
    let mut last = report_for(entry);
    if entry.mode == ProbeMode::Riscv {
        for _ in 0..2 {
            match &last.2 {
                Some(e) if !e.contains("access denied") => {
                    std::thread::sleep(Duration::from_secs(1));
                    last = report_for(entry);
                }
                _ => break,
            }
        }
    }
    last
}

/// en: `probe list --watch`: poll enumeration and print a `+`/`-` line as WCH devices are
/// plugged/unplugged, until Ctrl-C. Human-only (a live stream is not a single JSON object).
/// ja: `probe list --watch`。列挙を poll し、WCH device の挿抜を `+`/`-` 行で Ctrl-C まで表示。
fn watch_probes(cli: &Cli) -> ExitCode {
    if cli.json {
        return fail(
            cli,
            "probe.list",
            ErrorKind::Usage,
            "--watch streams events and has no single-object JSON form",
            Some("run `probe list --json` without --watch for a snapshot"),
        );
    }
    eprintln!("watching for WCH-Link / ISP devices (Ctrl-C to stop) ...");
    let mut present: Vec<(String, String)> = Vec::new(); // (key, description)
    loop {
        let entries = wch_devices().unwrap_or_default();
        let current: Vec<(String, String)> = entries
            .iter()
            .map(|e| {
                let key = e
                    .dev
                    .serial()
                    .map(str::to_owned)
                    .unwrap_or_else(|| e.dev.topology());
                let desc = format!(
                    "{:<5} {} {} {}",
                    mode_str(e.mode),
                    e.dev.usb_id(),
                    e.dev.serial().unwrap_or("-"),
                    e.dev.topology()
                );
                (key, desc)
            })
            .collect();
        // Removed devices.
        for (key, desc) in &present {
            if !current.iter().any(|(k, _)| k == key) {
                println!("- {desc}");
            }
        }
        // Added devices.
        for (key, desc) in &current {
            if !present.iter().any(|(k, _)| k == key) {
                println!("+ {desc}");
            }
        }
        // Flush so events appear live even when stdout is a pipe/file (block-buffered).
        let _ = std::io::Write::flush(&mut std::io::stdout());
        present = current;
        std::thread::sleep(Duration::from_millis(500));
    }
}

pub fn list(cli: &Cli, watch: bool) -> ExitCode {
    if watch {
        return watch_probes(cli);
    }
    // One USB enumeration for the whole listing (see `ch32rv_usb::with_one_enumeration`).
    ch32rv_usb::with_one_enumeration(|| list_once(cli))
}

fn list_once(cli: &Cli) -> ExitCode {
    let mut entries = match wch_devices() {
        Ok(e) => e,
        Err(e) => {
            return fail(
                cli,
                "probe.list",
                ErrorKind::DeviceOpenFailed,
                e.to_string(),
                Some("USB enumeration failed; check permissions/udev (`ch32rv doctor`)"),
            );
        }
    };

    // Kind first (WCH-Links, OEP on USB, OEP on the network), then the USB position, as numbers.
    entries.sort_by_key(|e| topology_key(&e.dev.topology()));
    let mut probes_json = Vec::new();
    let mut lines = Vec::new();
    let mut all_warnings = Vec::new();
    for entry in &entries {
        let (report, warnings, error) = report_for(entry);
        lines.push(row(&report, error.as_deref()));
        let mut v = match serde_json::to_value(&report) {
            Ok(v) => v,
            Err(e) => {
                return fail(
                    cli,
                    "probe.list",
                    ErrorKind::DeviceOpenFailed,
                    e.to_string(),
                    Some("USB enumeration failed; check permissions/udev (`ch32rv doctor`)"),
                );
            }
        };
        if let Some(obj) = v.as_object_mut() {
            obj.insert("kind".to_owned(), serde_json::json!("wchlink"));
            obj.insert(
                "address".to_owned(),
                serde_json::json!(wchlink_address(&report)),
            );
            if let Some(err) = error {
                obj.insert("probe_error".to_owned(), serde_json::Value::String(err));
            }
        }
        probes_json.push(v);
        all_warnings.extend(warnings);
    }
    // en: OEP probes on USB too (`kind: "oep"`), from their USB descriptors only - never opened, as
    // their broker may hold them. `serial` is the unit id. A UART-bridge OEP probe has no USB
    // identity of its own and is not listed (it is reached by its serial port).
    // ja: USB の OEP の probe も出す(`kind: "oep"`)。USB の記述子だけから作り、開かない(ブローカーが
    // 持っているかもしれない)。`serial` は unit id。UART bridge の probe は USB の同一性が無いので出さない。
    // en: OEP probes on the local network (DNS-SD `_oep._tcp`, transports §3): a probe also on
    // USB gets its `tcp` endpoint added, one only on the network is a row of its own (`serial` is
    // the announced unit id; nothing is opened).
    // ja: ネットワークの OEP の probe(DNS-SD)。USB にもあれば `tcp` を足し、無ければ行を足す(開かない)。
    let net = crate::mdns::browse(std::time::Duration::from_millis(600));
    // en: Another service may announce `_oep._tcp` too (the name is not registered): an instance is
    // listed only when a short confirm + describe at its endpoint answers the unit id it announced
    // (host guide §4.1); the rest are dropped with a warning. Looked at in parallel, a few seconds
    // at most; one whose broker runs was looked at already.
    // ja: `_oep._tcp` は他のサービスも名乗りうるので、短い confirm と describe で名乗った unit id が
    // 答えるものだけを出す。ほかは警告をつけて除く。
    let looks: Vec<_> = net
        .iter()
        .map(|f| {
            let addr = f.endpoint();
            std::thread::spawn(move || addr.as_deref().and_then(crate::oep::unit_at))
        })
        .collect();
    let said: Vec<Option<String>> = looks.into_iter().map(|h| h.join().ok().flatten()).collect();
    let mut verified = Vec::new();
    for (f, u) in net.into_iter().zip(said) {
        let ok = matches!((&f.unit_id, &u), (Some(a), Some(b)) if a.eq_ignore_ascii_case(b));
        if ok {
            verified.push(f);
        } else {
            all_warnings.push(Warning {
                code: "oep-tcp-unverified".to_owned(),
                msg: format!(
                    "{} announces _oep._tcp{} but {}: not listed",
                    f.endpoint().unwrap_or_else(|| f.instance.clone()),
                    f.unit_id
                        .as_deref()
                        .map(|u| format!(" as unit {u}"))
                        .unwrap_or_default(),
                    match u {
                        Some(u) => format!("describes itself as {u}"),
                        None => "does not answer as an OEP probe".to_owned(),
                    }
                ),
            });
        }
    }
    let mut net = verified;
    let mut oep_on_usb = crate::oep::oep_devices();
    oep_on_usb.sort_by_key(|d| topology_key(&d.topology()));
    for dev in oep_on_usb {
        let id = crate::oep::probe_id(&dev);
        let tcp = net
            .iter()
            .position(|f| {
                f.unit_id
                    .as_deref()
                    .is_some_and(|u| u.eq_ignore_ascii_case(&id))
            })
            .map(|i| net.remove(i))
            .and_then(|f| f.endpoint());
        let mut v = serde_json::json!({
            "kind": "oep",
            "address": format!("oep://{id}"),
            "model": dev.product(),
            "serial": dev.serial(),
            "usb": dev.usb_id(),
            "topology": dev.topology(),
            "ports": dev.serial_ports(),
        });
        if let (Some(t), Some(m)) = (tcp, v.as_object_mut()) {
            m.insert("tcp".into(), t.into());
        }
        // The firmware from the probe's describe, read lock-free and briefly (as discovery reads
        // its labels); `-` when it cannot be read now.
        let firmware = crate::oep::firmware_for_listing(&dev);
        if let Some(m) = v.as_object_mut() {
            m.insert("firmware".into(), firmware.clone().into());
        }
        lines.push(vec![
            format!("oep://{id}"),
            "oep".to_owned(),
            dev.usb_id(),
            dev.topology(),
            dev.product().unwrap_or("OEP probe").to_owned(),
            dev.serial_ports().join(","),
            firmware.unwrap_or_else(|| "-".to_owned()),
        ]);
        probes_json.push(v);
    }
    let mut network = Vec::new();
    net.sort_by(|a, b| a.unit_id.cmp(&b.unit_id));
    for f in net {
        let (Some(unit), Some(addr)) = (f.unit_id.clone(), f.endpoint()) else {
            continue;
        };
        lines.push(vec![
            format!("oep://{unit}"),
            "oep".to_owned(),
            "tcp".to_owned(),
            "network".to_owned(),
            crate::oep::net_model(&addr),
            addr.clone(),
            crate::oep::firmware_at(&addr).unwrap_or_else(|| "-".to_owned()),
        ]);
        network.push(serde_json::json!({
            "kind": "oep",
            "address": format!("oep://{unit}"),
            "firmware": crate::oep::firmware_at(&addr),
            "unit_id": unit,
            "tcp": addr,
            "instance": f.instance,
        }));
    }

    if cli.json {
        let mut env = ResultEnvelope::success("probe.list");
        env.result = Some(serde_json::json!({ "probes": probes_json, "network": network }));
        env.warnings = all_warnings;
        crate::print_envelope(&env)
    } else {
        if lines.is_empty() {
            eprintln!(
                "no WCH-Link / ISP / OEP devices found (run `ch32rv doctor` for diagnostics)"
            );
        } else {
            let head = [
                "ADDRESS", "MODE", "USB", "TOPOLOGY", "MODEL", "PORTS", "FIRMWARE",
            ];
            print!("{}", crate::parse::table(&head, &lines));
        }
        for w in &all_warnings {
            eprintln!("warning[{}]: {}", w.code, w.msg);
        }
        ExitCode::SUCCESS
    }
}

/// en: A WCH-Link's address, a `--probe` selector as it is and the one discovery lists:
/// `wchlink://<serial>`, or `wchlink://usb-<bus>-<ports>` for one without a serial.
/// ja: WCH-Link の住所(そのまま `--probe` に渡せる。discovery と同じ)。
fn wchlink_address(r: &ProbeReport) -> String {
    match (&r.serial, &r.topology) {
        (Some(s), _) => format!("wchlink://{s}"),
        (None, Some(t)) => format!("wchlink://usb-{t}"),
        (None, None) => "-".to_owned(),
    }
}

/// en: A USB position (`3-2.1.4`) as numbers, for sorting: `3-10` after `3-9`.
/// ja: USB の位置を数の並びにする(並べ替え用)。
pub(crate) fn topology_key(t: &str) -> Vec<u32> {
    t.split(['-', '.'])
        .map(|x| x.parse().unwrap_or(u32::MAX))
        .collect()
}

fn row(r: &ProbeReport, error: Option<&str>) -> Vec<String> {
    let fw = match (&r.firmware, error) {
        (Some(f), _) => {
            let bad = if f.known_bad == Some(true) {
                "  [KNOWN BAD]"
            } else {
                ""
            };
            format!("{} ({}, raw {}){bad}", f.norm, f.wch, f.raw)
        }
        (None, Some(e)) => format!("error: {e}"),
        (None, None) => "-".to_owned(),
    };
    vec![
        wchlink_address(r),
        r.mode.map(mode_str).unwrap_or("?").to_owned(),
        r.usb.clone().unwrap_or_else(|| "-".to_owned()),
        r.topology.clone().unwrap_or_else(|| "-".to_owned()),
        r.model.clone(),
        if r.ports.is_empty() {
            "-".to_owned()
        } else {
            r.ports.join(",")
        },
        fw,
    ]
}

pub fn info(cli: &Cli) -> ExitCode {
    // An OEP probe (`oep://`, or a serial port no WCH-Link owns) answers from its describe.
    match crate::oep::addr(cli, "probe.info") {
        Ok(Some(a)) if !matches!(a, crate::oep::OepAddr::Wch(_)) => {
            return crate::oep::probe_info(cli, &a);
        }
        Ok(_) => {}
        Err(c) => return c,
    }
    let entry = match select_entry(cli, "probe.info") {
        Ok(e) => e,
        Err(code) => return code,
    };
    let (report, warnings, error) = report_with_retry(&entry);

    if let Some(e) = error {
        // A probe-open failure is always exit 11 (device-open-failed); exit 13 (device-busy) is
        // reserved for the advisory-lock timeout and a typed USB-claimed error (see session_error).
        return fail(
            cli,
            "probe.info",
            ErrorKind::DeviceOpenFailed,
            e,
            Some("check permissions/driver binding, or whether another tool holds the probe"),
        );
    }

    if cli.json {
        let mut env = ResultEnvelope::success("probe.info");
        env.probe = Some(report);
        env.warnings = warnings;
        crate::print_envelope(&env)
    } else {
        print_probe_human(&report);
        for w in &warnings {
            eprintln!("warning[{}]: {}", w.code, w.msg);
        }
        ExitCode::SUCCESS
    }
}

pub(crate) fn print_probe_human(report: &ProbeReport) {
    println!("model:    {}", report.model);
    println!("mode:     {}", report.mode.map(mode_str).unwrap_or("?"));
    println!("usb:      {}", report.usb.as_deref().unwrap_or("-"));
    println!("serial:   {}", report.serial.as_deref().unwrap_or("-"));
    println!("topology: {}", report.topology.as_deref().unwrap_or("-"));
    if !report.ports.is_empty() {
        println!("ports:    {}", report.ports.join(", "));
    }
    if let Some(fw) = &report.firmware {
        let mode = fw
            .mode
            .as_deref()
            .map(|m| format!(", {m} firmware"))
            .unwrap_or_default();
        println!(
            "firmware: {} (WCH {}, raw {}{mode})",
            fw.norm, fw.wch, fw.raw
        );
    }
}

/// en: Parse --probe, resolving `name:` aliases via the config files and rejecting `index:`
/// under --non-interactive (docs/cli.ja.md §3.3-§3.4).
/// ja: --probe をパースする。`name:` は設定ファイルで解決し、`index:` は
/// --non-interactive 時に拒否する。
pub(crate) fn parse_selector(cli: &Cli, cmd: &str) -> Result<Option<Selector>, ExitCode> {
    let Some(raw) = cli.probe.as_deref() else {
        return Ok(None);
    };
    let sel: Selector = raw.parse().map_err(|e| match e {
        // en: An empty `--probe` is what an IDE recipe sends when no port was picked
        // (`{upload.port.address}` empty): say that, and stay fail-closed rather than guess a probe.
        // ja: 空の `--probe` は、port を選ばずに IDE の recipe が送る形。そう言い、probe は推測しない。
        ch32rv_usb::SelectorParseError::Empty => fail(
            cli,
            cmd,
            ErrorKind::Usage,
            "no port selected (`--probe` is empty)",
            Some(
                "pick the board's port (the IDE's port menu, or `arduino-cli upload -p <port>`), \
                 or name the probe with `--probe serial:<sn>` (`ch32rv probe list` lists them)",
            ),
        ),
        e => fail(cli, cmd, ErrorKind::Usage, format!("--probe: {e}"), None),
    })?;
    let sel = match sel {
        Selector::Name(name) => match crate::config::probe_alias(&name) {
            Some(aliased) => aliased.parse().map_err(|e| {
                fail(
                    cli,
                    cmd,
                    ErrorKind::Usage,
                    format!("alias `{name}` resolves to an invalid selector: {e}"),
                    None,
                )
            })?,
            None => {
                return Err(fail(
                    cli,
                    cmd,
                    ErrorKind::Usage,
                    format!(
                        "alias `{name}` not found in ch32rv.toml / ~/.config/ch32rv/config.toml"
                    ),
                    None,
                ));
            }
        },
        other => other,
    };
    Ok(Some(sel))
}

/// en: The `auto` monitor lets go of the Link when asked, so what is left is a command at work, a
/// monitor of an older ch32rv, or `monitor --source rtt`.
/// ja: `auto` の monitor は頼まれれば手放すので、残るのは実行中のコマンド、古い版の monitor、rtt の monitor。
const PROBE_BUSY_HINT: &str = "another ch32rv is using this probe: close its monitor or wait for the command to finish, or raise --lock-timeout";

/// en: Take the per-probe advisory lock (docs/cli.ja.md §3.7) for a direct-open command (gdb,
/// monitor uart/sdi) - `Session::attach` locks its own path. Keyed by the probe serial, or bus
/// topology when there is none. On timeout the exit-13 (device-busy) code is already emitted.
/// ja: 直接 open するコマンド(gdb・monitor uart/sdi)用に probe 単位 advisory lock を取る。
pub(crate) fn lock_probe(
    cli: &Cli,
    cmd: &str,
    entry: &Entry,
) -> Result<ch32rv_usb::DeviceLock, ExitCode> {
    ch32rv_usb::DeviceLock::acquire(&entry.lock_key(), Duration::from_secs(cli.lock_timeout))
        .map_err(|e| {
            fail(
                cli,
                cmd,
                ErrorKind::DeviceBusy,
                e.to_string(),
                Some(PROBE_BUSY_HINT),
            )
        })
}

pub(crate) fn fail(
    cli: &Cli,
    cmd: &str,
    kind: ErrorKind,
    msg: impl Into<String>,
    hint: Option<&str>,
) -> ExitCode {
    fail_with_candidates(cli, cmd, kind, msg, hint, Vec::new())
}

pub(crate) fn fail_with_candidates(
    cli: &Cli,
    cmd: &str,
    kind: ErrorKind,
    msg: impl Into<String>,
    hint: Option<&str>,
    candidates: Vec<serde_json::Value>,
) -> ExitCode {
    // en: Progress lines on stdout come out before the error on stderr: a pipe (an IDE) buffers
    // stdout, and a `chip:` line printed first showed after the error.
    // ja: stdout の経過の行をエラーより先に出す(パイプでは stdout が溜まり、先に出した行が後に見えた)。
    {
        use std::io::Write;
        let _ = std::io::stdout().flush();
    }
    let msg = msg.into();
    if cli.json {
        let mut env = ResultEnvelope::failure(cmd, kind, msg);
        if let Some(e) = env.error.as_mut() {
            e.hint = hint.map(str::to_owned);
            if !candidates.is_empty() {
                e.candidates = Some(candidates);
            }
        }
        let _ = crate::print_envelope(&env);
    } else {
        eprintln!("ch32rv: error[{}]: {msg}", kind.as_str());
        for c in &candidates {
            eprintln!("  candidate: {}", candidate_line(c));
        }
        if let Some(h) = hint {
            eprintln!("  hint: {h}");
        }
    }
    kind.exit_code().into()
}

/// en: A candidate as one line, its `address` (a `--probe` selector as it is) first so that it
/// can be copied alone: `wchlink://FBC18F0680B0  mode=riscv topology=3-3.4.2 usb=1a86:8010`.
/// ja: 候補を 1 行に。`address`(そのまま `--probe` に渡せる)を先頭に置き、単独でコピーできるように。
fn candidate_line(c: &serde_json::Value) -> String {
    let Some(obj) = c.as_object() else {
        return c.as_str().map_or_else(|| c.to_string(), str::to_owned);
    };
    let mut line = obj
        .get("address")
        .and_then(|a| a.as_str())
        .unwrap_or("")
        .to_owned();
    for (k, v) in obj.iter().filter(|(k, _)| k.as_str() != "address") {
        let v = v.as_str().map_or_else(|| v.to_string(), str::to_owned);
        line.push_str(&format!(
            "{}{k}={v}",
            if line.is_empty() {
                ""
            } else if line.contains('=') {
                " "
            } else {
                "  "
            }
        ));
    }
    line
}

thread_local! {
    static SPEED_OVERRIDE: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) };
}

/// en: Run `f` with [`attach`] using `speed` instead of `--speed`. For `recover --method auto`,
/// whose diagnosis may find the target answering only at low speed, and which then reuses the
/// ordinary option-byte commands. ja: `f` の間だけ `--speed` の代わりに `speed` で attach させる。
/// 診断で low でしか応答しなかった target に、既存の option 書込コマンドをそのまま使うため。
pub(crate) fn with_speed<T>(speed: &'static str, f: impl FnOnce() -> T) -> T {
    let prev = SPEED_OVERRIDE.with(|o| o.replace(Some(speed)));
    let out = f();
    SPEED_OVERRIDE.with(|o| o.set(prev));
    out
}

/// en: Shared attach boilerplate for every probe-routed command that talks to a target: select the
/// probe, require RISC-V mode, parse `--speed`, and attach (locking the probe, honoring `--chip`).
/// Errors are already rendered (via [`fail`] / [`session_error`]); callers just propagate the code.
/// ja: target と会話する probe 経路コマンド共通の attach。probe 選択→RISC-V mode 要求→`--speed`
/// 解釈→attach(lock + `--chip` 突合)。エラーは描画済みなので呼び出し側は code を返すだけ。
pub(crate) fn attach(cli: &Cli, cmd: &str) -> Result<Session, ExitCode> {
    let entry = select_entry(cli, cmd)?;
    if entry.mode != ProbeMode::Riscv {
        return Err(fail(
            cli,
            cmd,
            ErrorKind::CapabilityUnsupported,
            format!(
                "the probe is in {} mode; attaching to a target requires RISC-V mode",
                mode_str(entry.mode)
            ),
            riscv_mode_hint(entry.mode),
        ));
    }
    let spec = SPEED_OVERRIDE
        .with(|o| o.get())
        .unwrap_or(cli.speed.as_str());
    let (speed, mut warnings) =
        parse::speed(spec).map_err(|m| fail(cli, cmd, ErrorKind::Usage, m, None))?;
    let timeout = Duration::from_millis(cli.timeout.map(|s| s * 1000).unwrap_or(3000));
    let mut session = Session::attach(
        &entry,
        speed,
        timeout,
        Duration::from_secs(cli.lock_timeout),
        cli.chip.as_deref(),
        cli.db.as_deref(),
        &mut warnings,
    )
    .map_err(|e| session_error(cli, cmd, e))?;
    session
        .select_core(cli.core)
        .map_err(|e| fail(cli, cmd, ErrorKind::CapabilityUnsupported, e, None))?;
    Ok(session)
}

/// en: Render a [`SessionError`] as the CLI failure envelope with an actionable hint. The single
/// home for this mapping so the wording cannot drift between commands.
/// ja: `SessionError` を CLI 失敗 envelope + 実用的な hint として描画。コマンド間で文言がぶれない
/// よう一箇所に集約。
pub(crate) fn session_error(cli: &Cli, cmd: &str, e: SessionError) -> ExitCode {
    use ch32rv_usb::UsbError;
    use ch32rv_wchlink::WchLinkError;
    match e {
        SessionError::ChipMismatch(msg) => fail(
            cli,
            cmd,
            ErrorKind::TargetAmbiguous,
            msg,
            Some("pass the correct --chip, or omit it to use auto-detection"),
        ),
        SessionError::ImageMismatch(msg) => fail(
            cli,
            cmd,
            ErrorKind::TargetAmbiguous,
            msg,
            Some(crate::session::IMAGE_CHIP_HINT),
        ),
        SessionError::DbOverlay(msg) => fail(
            cli,
            cmd,
            ErrorKind::Usage,
            msg,
            Some("--db takes the same columns as crates/target/generated/skus.csv"),
        ),
        SessionError::ChipNotInDb(msg) => fail(
            cli,
            cmd,
            ErrorKind::TargetNotInDb,
            msg,
            Some(
                "omit --chip to use auto-detection, or run `ch32rv db list` for the names this build knows",
            ),
        ),
        SessionError::Open(err) | SessionError::ProbeInfo(err) => {
            // Classify off the *typed* error, never a substring of its Display text.
            let (kind, hint) = match &err {
                WchLinkError::Usb(UsbError::Busy(_)) => (
                    ErrorKind::DeviceBusy,
                    "another process has claimed this probe; close it and retry".to_owned(),
                ),
                WchLinkError::Usb(UsbError::AccessDenied(_)) => (
                    ErrorKind::DeviceOpenFailed,
                    crate::session::access_denied_fix(),
                ),
                _ => (
                    ErrorKind::DeviceOpenFailed,
                    "check the probe connection, or whether another tool holds it".to_owned(),
                ),
            };
            fail(cli, cmd, kind, err.to_string(), Some(&hint))
        }
        SessionError::NoTarget => fail(
            cli,
            cmd,
            ErrorKind::TargetNoResponse,
            SessionError::NoTarget.to_string(),
            Some(crate::session::NO_TARGET_HINT),
        ),
        SessionError::Attach(msg) => fail(
            cli,
            cmd,
            ErrorKind::AttachFailed,
            msg,
            Some(
                "check that the target is powered and wired to the probe, or retry at a lower debug speed (--speed low)",
            ),
        ),
        SessionError::Busy(err) => fail(
            cli,
            cmd,
            ErrorKind::DeviceBusy,
            err.to_string(),
            Some(PROBE_BUSY_HINT),
        ),
    }
}

/// Open the probe and read its firmware major/minor + mode (for `probe firmware ...`).
fn read_firmware(
    cli: &Cli,
    cmd: &str,
) -> Result<(wchlink::Variant, u8, u8, Option<wchlink::FwMode>), ExitCode> {
    let entry = select_entry(cli, cmd)?;
    let mut link = WchLink::open(&entry.dev)
        .map_err(|e| fail(cli, cmd, ErrorKind::DeviceOpenFailed, e.to_string(), None))?;
    let info = link
        .probe_info()
        .map_err(|e| fail(cli, cmd, ErrorKind::DeviceOpenFailed, e.to_string(), None))?;
    Ok((info.variant, info.fw_major, info.fw_minor, info.fw_mode))
}

/// `probe firmware info`: the probe's firmware version (raw / WCH notation), mode, known-bad status.
pub fn firmware_info(cli: &Cli) -> ExitCode {
    const CMD: &str = "probe.firmware.info";
    let (variant, maj, min, mode) = match read_firmware(cli, CMD) {
        Ok(v) => v,
        Err(c) => return c,
    };
    let fw = FirmwareVersion::from_major_minor(maj, min);
    let bad = known_bad_firmware(variant, mode, maj, min);
    let mode = mode.map(|m| m.as_str());
    if cli.json {
        let mut env = ResultEnvelope::success(CMD);
        env.result = Some(serde_json::json!({
            "firmware": fw.norm,
            "variant": variant.id(),
            "raw": fw.raw,
            "wch": fw.wch,
            "firmware_mode": mode,
            "known_bad": bad.is_some(),
            "known_bad_reason": bad,
        }));
        crate::print_envelope(&env)
    } else {
        println!("firmware:  {maj}.{min} (WCH {}, raw {})", fw.wch, fw.raw);
        if let Some(m) = &mode {
            println!("mode:      {m}");
        }
        match bad {
            Some(reason) => println!("known-bad: YES - {reason}"),
            None => println!("known-bad: no"),
        }
        ExitCode::SUCCESS
    }
}

/// `probe firmware check [--min <major.minor>]`: for CI. Exit 12 when the firmware is known-bad or
/// below `--min`; exit 0 otherwise.
pub fn firmware_check(cli: &Cli, min: Option<&str>) -> ExitCode {
    const CMD: &str = "probe.firmware.check";
    let (variant, maj, mn, mode) = match read_firmware(cli, CMD) {
        Ok(v) => v,
        Err(c) => return c,
    };
    if let Some(reason) = known_bad_firmware(variant, mode, maj, mn) {
        return fail(
            cli,
            CMD,
            ErrorKind::DeviceFirmwareKnownBad,
            format!("probe firmware {maj}.{mn} is known-bad: {reason}"),
            Some("update the probe firmware (WCH-LinkUtility / `probe firmware update`)"),
        );
    }
    if let Some(m) = min {
        let Some((rmaj, rmin)) = parse_version(m) else {
            return fail(
                cli,
                CMD,
                ErrorKind::Usage,
                format!("bad --min {m:?} (use major.minor, e.g. 2.20)"),
                None,
            );
        };
        if (maj, mn) < (rmaj, rmin) {
            return fail(
                cli,
                CMD,
                ErrorKind::DeviceFirmwareUnsupported,
                format!("probe firmware {maj}.{mn} is below the required {rmaj}.{rmin}"),
                Some("update the probe firmware"),
            );
        }
    }
    if cli.json {
        let mut env = ResultEnvelope::success(CMD);
        env.result = Some(serde_json::json!({
            "firmware": format!("{maj}.{mn}"),
            "min": min,
        }));
        crate::print_envelope(&env)
    } else {
        println!("probe firmware {maj}.{mn}: OK");
        ExitCode::SUCCESS
    }
}

/// Parse a `major.minor` version.
fn parse_version(s: &str) -> Option<(u8, u8)> {
    let (a, b) = s.trim().split_once('.')?;
    Some((a.trim().parse().ok()?, b.trim().parse().ok()?))
}

/// `probe mode get`: the probe's current mode (RISC-V vs DAP/ARM), from VID:PID and the firmware.
/// en: `probe firmware exit-iap` - leave IAP mode without writing anything. IAP entry is
/// persistent (a probe left in IAP stays there across a power cycle even with an intact
/// application), and the end frame `83 02 0000` is what makes the bootloader jump, so this is the
/// escape hatch for a probe that was put into IAP but does not need new firmware.
/// ja: `probe firmware exit-iap`。何も書かずに IAP mode を抜ける。IAP entry は不揮発で、app が
/// 無傷でも電源再投入では戻らない。jump させるのは終了 frame(`83 02 0000`)なので、これが
/// 「IAP に入れたが firmware は要らない」個体の脱出口になる。
pub fn firmware_exit_iap(cli: &Cli) -> ExitCode {
    use ch32rv_wchlink::iap::IapDevice;

    const CMD: &str = "probe.firmware.exit-iap";
    const REENUMERATE_TIMEOUT: Duration = Duration::from_secs(20);

    let entry = match select_entry(cli, CMD) {
        Ok(e) => e,
        Err(c) => return c,
    };
    if entry.mode != ProbeMode::Iap {
        return fail(
            cli,
            CMD,
            ErrorKind::CapabilityUnsupported,
            format!("probe is in {} mode, not IAP", mode_str(entry.mode)),
            None,
        );
    }
    let ours = Comeback::of(&entry.dev);
    let mut dev = match IapDevice::open(&entry.dev) {
        Ok(d) => d,
        Err(e) => return fail(cli, CMD, ErrorKind::DeviceOpenFailed, e.to_string(), None),
    };
    if let Err(e) = dev.end() {
        return fail(cli, CMD, ErrorKind::TransferFailed, e.to_string(), None);
    }
    let mut after = None;
    for _ in 0..5 {
        let Some(e) = wait_for_mode(&ours, ProbeMode::Riscv, REENUMERATE_TIMEOUT) else {
            break;
        };
        if let Ok(mut link) = WchLink::open(&e.dev)
            && let Ok(i) = link.probe_info()
        {
            after = Some(format!("{}.{}", i.fw_major, i.fw_minor));
            break;
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    if cli.json {
        let mut env = ResultEnvelope::success(CMD);
        env.result = Some(serde_json::json!({ "firmware": after, "left_iap": after.is_some() }));
        return crate::print_envelope(&env);
    }
    match &after {
        Some(v) => println!("left IAP mode; firmware {v}"),
        None => println!(
            "sent the end frame; the probe has not come back as a normal probe (its application may be incomplete - write one with `probe firmware update`)"
        ),
    }
    ExitCode::SUCCESS
}

/// en: What tells the probe we made re-enumerate from the others. Its USB id changes and its IAP
/// mode has no serial, so the port it is in is the identity; the serial does as well once it is a
/// normal probe again. Taken before the probe is told to leave.
/// ja: 再列挙させた probe を、ほかの probe と見分けるもの。PID は変わり、IAP mode は serial を
/// 持たないので、つながっている口で見分ける。普通の probe に戻れば serial でもよい。
/// probe に指示を出す前に作る。
struct Comeback {
    /// The position, only when the OS gives the port chain.
    port: Option<String>,
    serial: Option<String>,
    /// en: The positions of the other devices present then. ja: そのとき居た、ほかの device の位置。
    others: Vec<String>,
}

impl Comeback {
    fn of(dev: &UsbDeviceInfo) -> Self {
        let own = dev.topology();
        Self {
            port: dev.stable_topology(),
            serial: dev.serial().filter(|s| !s.is_empty()).map(str::to_owned),
            others: wch_devices()
                .unwrap_or_default()
                .iter()
                .map(|e| e.dev.topology())
                .filter(|t| *t != own)
                .collect(),
        }
    }

    /// en: Which of `found` (position, serial) is ours. Without a port chain, a lone device that
    /// was not there before; with one, never a device in another port, even when it is the only
    /// one: `4348:55e0` is also a chip's factory ISP, and the caller may be about to write.
    /// ja: `found`(位置、serial)のどれが目当てか。口が分からないときだけ、前に居なかった唯一の
    /// 1 台を採る。口が分かるなら、別の口のものは 1 台きりでも採らない(`4348:55e0` は石の工場
    /// ISP でもあり、呼び出し側はこれから書くかもしれない)。
    fn pick(&self, found: &[(String, Option<String>)]) -> Option<usize> {
        if let Some(port) = &self.port
            && let Some(i) = found.iter().position(|(t, _)| t == port)
        {
            return Some(i);
        }
        if let Some(serial) = &self.serial
            && let Some(i) = found.iter().position(|(_, s)| s.as_ref() == Some(serial))
        {
            return Some(i);
        }
        if self.port.is_some() {
            return None;
        }
        let mut new = (0..found.len()).filter(|&i| !self.others.contains(&found[i].0));
        match (new.next(), new.next()) {
            (Some(i), None) => Some(i),
            _ => None,
        }
    }
}

/// en: Wait until the probe `ours` shows up in `want` mode, or the deadline passes.
/// ja: `ours` の probe が `want` mode で現れるのを待つ。
fn wait_for_mode(ours: &Comeback, want: ProbeMode, timeout: Duration) -> Option<Entry> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if let Ok(devs) = wch_devices() {
            let mut same_mode = devs
                .into_iter()
                .filter(|e| e.mode == want)
                .collect::<Vec<_>>();
            let found = same_mode
                .iter()
                .map(|e| (e.dev.topology(), e.dev.serial().map(str::to_owned)))
                .collect::<Vec<_>>();
            if let Some(i) = ours.pick(&found) {
                return Some(same_mode.swap_remove(i));
            }
        }
        if std::time::Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// What the image table (ch32-device-data `index/link_firmware.csv`, by sha256) says about an
/// image for `probe firmware update`.
#[derive(Debug, PartialEq, Eq)]
enum ImageCheck {
    /// en: Not in the table: the probe model cannot be checked (warning `image-model-unverified`).
    /// ja: 表に無い。probe 型番を照合できない(warning)。
    Unlisted,
    /// en: The application image (`application` row) for the connected probe's model.
    /// ja: つないだ probe の型番の application image。
    Matches(ch32rv_target::LinkFirmware),
    /// en: The application image of some model, while the probe's model is not known (it sits
    /// in IAP mode, which does not report one).
    /// ja: application image だが、probe の型番が分からない(IAP mode は型番を返さない)。
    ModelUnknown(ch32rv_target::LinkFirmware),
    /// en: Refuse the image: (message, hint).
    /// ja: 拒否する(message, hint)。
    Refuse(String, String),
}

/// en: The `application` (application-only) image the table lists for the probe `variant` (its
/// device and MCU) / `mode`. ja: variant(device + MCU)/ `mode` の application image のファイル名。
fn app_image_for(variant: &str, mode: &str) -> Option<&'static str> {
    ch32rv_target::link_firmwares()
        .map(|(_, f)| f)
        .find(|f| {
            ch32rv_target::link_variant_id(f.device, f.mcu) == Some(variant)
                && f.mode == mode
                && f.role == "application"
        })
        .map(|f| f.file)
}

/// en: How an image row names its probe: `WCH-LinkE 2.22`, `WCH-Link ARM 2.12`, and the MCU when
/// one device came on several (`WCH-LinkE on CH32V307 2.4`); `?` for a version the data lacks.
/// ja: 行の probe の書き方。版が無ければ `?`。
fn image_what(f: &ch32rv_target::LinkFirmware) -> String {
    let several = ch32rv_target::LINK_VARIANTS
        .iter()
        .filter(|(d, _, _)| *d == f.device)
        .count()
        > 1;
    let mut s = f.device.to_owned();
    if several {
        s.push_str(&format!(" on {}", f.mcu));
    }
    if !f.mode.is_empty() {
        s.push_str(&format!(" {}", f.mode));
    }
    s.push(' ');
    s.push_str(if f.version.is_empty() { "?" } else { f.version });
    s
}

/// en: Check a table hit against the probe. `probe` is None when its model is not known (before
/// a device is opened, or in IAP mode). A `with-bootloader` row (bootloader + application) is
/// refused whatever the probe; an `application` row for another model than the probe's is refused. `mode`
/// is not compared: only the CH549 WCH-Link has RISC-V / ARM images, and it is not updated here.
/// ja: 表の行を probe と照らす。`with-bootloader` 行(BL 付き)は常に拒否、別型番の `application` 行も拒否。
/// `mode` は照合しない(RV/ARM の image を持つのは CH549 だけで、ここでは更新しない)。
fn check_image(
    known: Option<ch32rv_target::LinkFirmware>,
    probe: Option<wchlink::Variant>,
) -> ImageCheck {
    let Some(f) = known else {
        return ImageCheck::Unlisted;
    };
    let what = image_what(&f);
    let image_variant = ch32rv_target::link_variant_id(f.device, f.mcu);
    if f.role != "application" {
        return ImageCheck::Refuse(
            format!(
                "the image is WCH's {} ({what}): the IAP bootloader with the application after it, for an external programmer at 0x08000000, not for IAP",
                f.file
            ),
            match image_variant.and_then(|id| app_image_for(id, f.mode)) {
                Some(app) => format!("write Firmware_Link/{app}, the application alone"),
                None => "write the application-only Firmware_Link/FIRMWARE_*.bin".to_owned(),
            },
        );
    }
    let Some(v) = probe else {
        return ImageCheck::ModelUnknown(f);
    };
    // By device and MCU: a device that came on several MCUs (the WCH-LinkE) runs only its own.
    if image_variant == Some(v.id().as_str()) {
        return ImageCheck::Matches(f);
    }
    ImageCheck::Refuse(
        format!(
            "the image is WCH's {} ({what}), the firmware of another probe model - this probe is {}",
            f.file,
            v.name()
        ),
        match app_image_for(&v.id(), "") {
            Some(app) => format!("the {} image is Firmware_Link/{app}", v.name()),
            None => format!(
                "WCH-LinkUtility's Firmware_Link/ has no image for {}",
                v.name()
            ),
        },
    )
}

/// en: `probe firmware update --image <file>` - rewrite the probe's OWN firmware over IAP
/// (wch-protocols protocols/pc-to-link.ja.md#iap). The probe leaves RISC-V mode, re-enumerates as
/// `4348:55e0`, takes the image twice (write pass + verify pass) and jumps back into the new
/// application. A probe already sitting in IAP mode is written directly - that is the rescue
/// path for an interrupted update. The target is never touched.
/// ja: `probe firmware update --image <file>`。probe 自身の firmware を IAP 経由で書き換える。
/// 既に IAP mode の probe はそのまま書ける(中断した更新の復旧経路)。target には触れない。
pub fn firmware_update(cli: &Cli, image_path: &std::path::Path) -> ExitCode {
    use ch32rv_contract::event::Event;
    use ch32rv_contract::progress::ProgressSink;
    use ch32rv_wchlink::iap::{self, IapDevice, Pass};

    const CMD: &str = "probe.firmware.update";
    const REENUMERATE_TIMEOUT: Duration = Duration::from_secs(20);

    let image = match std::fs::read(image_path) {
        Ok(d) => d,
        Err(e) => {
            return fail(
                cli,
                CMD,
                ErrorKind::Usage,
                format!("cannot read {}: {e}", image_path.display()),
                Some(
                    "probe firmware is not bundled: get it from WCH-LinkUtility (https://www.wch.cn/downloads/WCH-LinkUtility_ZIP.html), Firmware_Link/FIRMWARE_CH32V305.bin for a WCH-LinkE",
                ),
            );
        }
    };
    if image.is_empty() {
        return fail(cli, CMD, ErrorKind::Usage, "image is empty", None);
    }
    // The images WCH shipped (WCH-LinkUtility, MounRiver Studio) are known by sha256 (ch32-device-data
    // `index/link_firmware.csv`): such an image says which probe model it is for.
    let sha256: String = {
        use sha2::Digest as _;
        sha2::Sha256::digest(&image)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    };
    let known = ch32rv_target::link_firmware(&sha256);
    if let ImageCheck::Refuse(msg, hint) = check_image(known, None) {
        return fail(cli, CMD, ErrorKind::Usage, msg, Some(&hint));
    }
    let info = iap::inspect(&image);
    // The most likely accident: WCH ships `*-APP-IAP.bin` (bootloader + application) next to the
    // application-only image. Writing the former over IAP puts a bootloader image where the
    // application belongs.
    if let Some(bl) = info.bootloader_prefix {
        return fail(
            cli,
            CMD,
            ErrorKind::Usage,
            format!(
                "{} carries a {bl:#x}-byte bootloader before the application - that file is for an external programmer at 0x08000000, not for IAP",
                image_path.display()
            ),
            Some(
                "write the application-only image next to it (Firmware_Link/FIRMWARE_*.bin; FIRMWARE_CH32V305.bin for a WCH-LinkE)",
            ),
        );
    }
    let image_version = info.version.map(|(a, b)| format!("{a}.{b}"));
    let known_json = known.map(|f| {
        serde_json::json!({
            "device": f.device,
            "mcu": f.mcu,
            "mode": (!f.mode.is_empty()).then_some(f.mode),
            "role": f.role,
            "file": f.file,
            "version": (!f.version.is_empty()).then_some(f.version),
        })
    });

    // `--dry-run`: everything that can be said about the image without opening a device.
    if cli.dry_run {
        let frames = image.len().div_ceil(iap::CHUNK);
        let usb_ids = info
            .pids
            .iter()
            .map(|p| format!("{:04x}:{p:04x}", wchlink::VID_WCH))
            .collect::<Vec<_>>();
        if cli.json {
            let mut env = ResultEnvelope::success(CMD);
            env.result = Some(serde_json::json!({
                "dry_run": true,
                "image": {
                    "path": image_path.display().to_string(),
                    "bytes": image.len(),
                    "version": image_version,
                    "usb_ids": usb_ids,
                    "riscv": info.looks_riscv,
                    "sha256": sha256,
                    "known": known_json,
                },
                "frames_per_pass": frames,
            }));
            return crate::print_envelope(&env);
        }
        println!("image:    {}", image_path.display());
        println!("bytes:    {}", image.len());
        println!(
            "version:  {} (from bcdDevice)",
            image_version.as_deref().unwrap_or("unknown")
        );
        println!(
            "usb ids:  {}",
            if usb_ids.is_empty() {
                "none found".to_owned()
            } else {
                usb_ids.join(", ")
            }
        );
        println!("riscv:    {}", if info.looks_riscv { "yes" } else { "no" });
        println!("sha256:   {sha256}");
        match known {
            Some(f) => println!(
                "known:    WCH {} for {} ({})",
                f.file,
                image_what(&f),
                f.role
            ),
            None => println!("known:    no (not an image WCH shipped)"),
        }
        println!("plan:     enter IAP, write {frames} frames, verify {frames} frames, end");
        println!("dry-run:  no device opened");
        return ExitCode::SUCCESS;
    }

    let entry = match select_entry(cli, CMD) {
        Ok(e) => e,
        Err(c) => return c,
    };
    let ours = Comeback::of(&entry.dev);
    let _lock = match lock_probe(cli, CMD, &entry) {
        Ok(l) => l,
        Err(c) => return c,
    };

    let mut before: Option<String> = None;
    let resumed_in_iap = entry.mode == ProbeMode::Iap;
    match entry.mode {
        // Rescue: the probe is already in its bootloader, so no entry command is needed. IAP
        // mode does not report the probe model, so the image cannot be matched against it.
        ProbeMode::Iap => match check_image(known, None) {
            ImageCheck::ModelUnknown(f) => crate::warn(
                "image-model-unverified",
                format!(
                    "the probe is in IAP mode, which does not report its model; the image is WCH's {} for a {}",
                    f.file, f.device
                ),
            ),
            _ => crate::warn(
                "image-model-unverified",
                "the probe is in IAP mode, which does not report its model, and the image is not one WCH shipped; for a WCH-LinkE it must be Firmware_Link/FIRMWARE_CH32V305.bin",
            ),
        },
        ProbeMode::Riscv => {
            let mut link = match WchLink::open(&entry.dev) {
                Ok(l) => l,
                Err(e) => return fail(cli, CMD, ErrorKind::DeviceOpenFailed, e.to_string(), None),
            };
            let probe_info = match link.probe_info() {
                Ok(i) => i,
                Err(e) => return fail(cli, CMD, ErrorKind::DeviceOpenFailed, e.to_string(), None),
            };
            if probe_info.variant != wchlink::Variant::LinkE {
                return fail(
                    cli,
                    CMD,
                    ErrorKind::CapabilityUnsupported,
                    format!(
                        "IAP update is verified for the WCH-LinkE only (this probe is {})",
                        probe_info.variant.name()
                    ),
                    Some("use WCH-LinkUtility on Windows for other probe models"),
                );
            }
            // A LinkE runs a CH32V305, so its firmware is RISC-V; the CH549 Link images in the
            // same directory are 8051 code and would brick it.
            if !info.looks_riscv {
                return fail(
                    cli,
                    CMD,
                    ErrorKind::Usage,
                    "image does not start with a RISC-V jal - it is not CH32V probe firmware",
                    Some("the WCH-LinkE image is Firmware_Link/FIRMWARE_CH32V305.bin"),
                );
            }
            // The image announces the PIDs it will enumerate as; a LinkE image carries the
            // RISC-V-mode one. Refuse anything that does not.
            if !info.pids.is_empty() && !info.pids.contains(&wchlink::PID_LINK_RISCV) {
                return fail(
                    cli,
                    CMD,
                    ErrorKind::Usage,
                    format!(
                        "image does not look like WCH-LinkE firmware (embedded USB ids: {})",
                        info.pids
                            .iter()
                            .map(|p| format!("{:04x}:{p:04x}", wchlink::VID_WCH))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                    None,
                );
            }
            // Nothing in a WCH probe image names its probe model (the USB product string is
            // "WCH-Link" in all of them); only an image the table knows by sha256 says it.
            match check_image(known, Some(probe_info.variant)) {
                ImageCheck::Matches(_) => {}
                ImageCheck::Refuse(msg, hint) => {
                    return fail(cli, CMD, ErrorKind::Usage, msg, Some(&hint));
                }
                ImageCheck::Unlisted | ImageCheck::ModelUnknown(_) => crate::warn(
                    "image-model-unverified",
                    "the image is not one WCH shipped, so it cannot be checked against the probe model; for a WCH-LinkE it must be Firmware_Link/FIRMWARE_CH32V305.bin",
                ),
            }
            before = Some(format!("{}.{}", probe_info.fw_major, probe_info.fw_minor));
            if let Err(why) = confirm_destructive(
                cli,
                &format!(
                    "Rewrite the firmware of probe {} ({} -> {})? It re-enumerates into IAP mode; an interruption leaves it there.",
                    entry.dev.serial().unwrap_or("?"),
                    before.as_deref().unwrap_or("?"),
                    image_version.as_deref().unwrap_or("?"),
                ),
            ) {
                return fail(
                    cli,
                    CMD,
                    ErrorKind::Usage,
                    why,
                    Some("pass --yes to confirm"),
                );
            }
            if let Err(e) = link.enter_iap() {
                return fail(cli, CMD, ErrorKind::TransferFailed, e.to_string(), None);
            }
            drop(link);
        }
        other => {
            return fail(
                cli,
                CMD,
                ErrorKind::CapabilityUnsupported,
                format!("cannot update from {} mode", mode_str(other)),
                Some("switch to RISC-V mode first (`ch32rv probe mode set riscv`)"),
            );
        }
    }

    let sink = crate::progress::sink(cli);
    sink.event(&Event::Phase {
        name: if resumed_in_iap {
            "iap-resume".into()
        } else {
            "iap-enter".into()
        },
        total: None,
    });
    let iap_entry = match wait_for_mode(&ours, ProbeMode::Iap, REENUMERATE_TIMEOUT) {
        Some(e) => e,
        None => {
            return fail(
                cli,
                CMD,
                ErrorKind::DeviceNotFound,
                "the probe did not re-enumerate in IAP mode (4348:55e0)",
                Some(
                    "under usbipd the new USB id is not forwarded automatically: attach it to the VM, then re-run this command (it resumes from IAP mode)",
                ),
            );
        }
    };

    let mut dev = match IapDevice::open(&iap_entry.dev) {
        Ok(d) => d,
        Err(e) => {
            return fail(
                cli,
                CMD,
                ErrorKind::DeviceOpenFailed,
                e.to_string(),
                Some("the probe is in IAP mode; re-run this command once it can be opened"),
            );
        }
    };
    let total = image.len() as u64;
    sink.event(&Event::Phase {
        name: Pass::Write.as_str().into(),
        total: Some(total),
    });
    let mut phase = Pass::Write;
    let result = dev.update(&image, |pass, done| {
        if pass != phase {
            phase = pass;
            sink.event(&Event::Phase {
                name: pass.as_str().into(),
                total: Some(total),
            });
        }
        sink.event(&Event::Progress {
            phase: pass.as_str().into(),
            done,
            total: Some(total),
        });
    });
    if let Err(e) = result {
        return fail(
            cli,
            CMD,
            ErrorKind::TransferFailed,
            e.to_string(),
            Some(
                "the probe is still in IAP mode and its application is incomplete: re-run this command to write it again",
            ),
        );
    }

    // The probe jumps into the new application and comes back as a normal probe. Right after a
    // re-enumeration the CDC function is claimed before the vendor interface is ready, so the
    // first open can fail with "interface is busy" - retry rather than call it a no-show
    // (wch-protocols protocols/pc-to-link.ja.md#quirks, the same race `report_with_retry` handles).
    let mut after = None;
    for attempt in 0..5 {
        let Some(e) = wait_for_mode(&ours, ProbeMode::Riscv, REENUMERATE_TIMEOUT) else {
            break;
        };
        if let Ok(mut link) = WchLink::open(&e.dev)
            && let Ok(i) = link.probe_info()
        {
            after = Some(format!("{}.{}", i.fw_major, i.fw_minor));
            break;
        }
        sink.event(&Event::Retry {
            phase: "reopen".into(),
            attempt: attempt + 1,
            cause: "probe not openable yet after re-enumeration".into(),
        });
        std::thread::sleep(Duration::from_secs(1));
    }

    if cli.json {
        let mut env = ResultEnvelope::success(CMD);
        env.result = Some(serde_json::json!({
            "image": {
                "path": image_path.display().to_string(),
                "bytes": image.len(),
                "version": image_version,
                "sha256": sha256,
                "known": known_json,
            },
            "firmware_before": before,
            "firmware_after": after,
        }));
        return crate::print_envelope(&env);
    }
    match (&before, &after) {
        (Some(b), Some(a)) => println!(
            "firmware {b} -> {a} ({} bytes written and verified)",
            image.len()
        ),
        (_, Some(a)) => println!(
            "firmware now {a} ({} bytes written and verified)",
            image.len()
        ),
        _ => println!(
            "wrote and verified {} bytes; the probe did not answer yet after re-enumerating (check `ch32rv probe list`)",
            image.len()
        ),
    }
    ExitCode::SUCCESS
}

pub fn mode_get(cli: &Cli) -> ExitCode {
    const CMD: &str = "probe.mode.get";
    let entry = match select_entry(cli, CMD) {
        Ok(e) => e,
        Err(c) => return c,
    };
    let usb_mode = mode_str(entry.mode);
    let fw_mode = WchLink::open(&entry.dev)
        .and_then(|mut l| l.probe_info())
        .ok()
        .and_then(|i| i.fw_mode.map(|m| m.as_str().to_owned()));
    if cli.json {
        let mut env = ResultEnvelope::success(CMD);
        env.result = Some(serde_json::json!({
            "mode": usb_mode,
            "vid": format!("0x{:04x}", entry.dev.vid()),
            "pid": format!("0x{:04x}", entry.dev.pid()),
            "firmware_mode": fw_mode,
        }));
        crate::print_envelope(&env)
    } else {
        println!(
            "mode:  {usb_mode}  (USB {:04x}:{:04x}{})",
            entry.dev.vid(),
            entry.dev.pid(),
            fw_mode
                .as_deref()
                .map(|m| format!("; firmware reports {m}"))
                .unwrap_or_default()
        );
        ExitCode::SUCCESS
    }
}

/// Confirm a mode switch on the terminal (fail-closed under `--non-interactive`).
/// en: The gate in front of a destructive step (docs/cli.ja.md §1.5): `--yes` skips the prompt,
/// `--non-interactive` without `--yes` refuses instead of prompting, otherwise ask on the terminal.
/// `Err` carries the reason, which the caller reports as a usage error.
/// ja: 破壊操作の前段(docs/cli.ja.md §1.5)。`--yes` で確認省略、`--non-interactive` は `--yes`
/// が無ければ拒否、それ以外は端末で確認する。`Err` は理由(呼び出し側が usage error にする)。
pub(crate) fn confirm_destructive(cli: &Cli, prompt: &str) -> Result<(), &'static str> {
    use std::io::Write as _;
    if cli.yes {
        return Ok(());
    }
    if cli.non_interactive {
        return Err("refusing a destructive step without --yes (--non-interactive)");
    }
    eprint!("{prompt} [y/N] ");
    let _ = std::io::stderr().flush();
    let mut s = String::new();
    let _ = std::io::stdin().read_line(&mut s);
    if matches!(s.trim(), "y" | "Y" | "yes" | "YES") {
        Ok(())
    } else {
        Err("aborted")
    }
}

/// `probe mode set <riscv|dap>` — switch a WCH-LinkE between RISC-V and DAP/ARM mode. The probe
/// re-enumerates (its USB PID changes), so this fails closed on the CH549 (no switch support) and
/// reports the re-enumeration. RISC-V->DAP sends `81 ff 01 41`; DAP->RISC-V sends `81 ff 01 52`
/// to the 0x8012 device's OUT endpoint.
pub fn mode_set(cli: &Cli, mode: crate::args::ProbeModeSet) -> ExitCode {
    use crate::args::ProbeModeSet;
    const CMD: &str = "probe.mode.set";
    let entry = match select_entry(cli, CMD) {
        Ok(e) => e,
        Err(c) => return c,
    };
    let (target, target_str) = match mode {
        ProbeModeSet::Riscv => (ProbeMode::Riscv, "riscv"),
        ProbeModeSet::Dap => (ProbeMode::Dap, "dap"),
    };
    if entry.mode == target {
        if cli.json {
            let mut env = ResultEnvelope::success(CMD);
            env.result = Some(serde_json::json!({ "mode": target_str, "changed": false }));
            return crate::print_envelope(&env);
        }
        println!("already in {target_str} mode");
        return ExitCode::SUCCESS;
    }
    if let Err(why) = confirm_destructive(
        cli,
        &format!(
            "Switch probe {} to {target_str} mode? It re-enumerates (USB PID changes).",
            entry.dev.serial().unwrap_or("?")
        ),
    ) {
        return fail(
            cli,
            CMD,
            ErrorKind::Usage,
            why,
            Some("pass --yes to confirm"),
        );
    }
    let serial = entry.dev.serial().map(str::to_owned);
    match (entry.mode, target) {
        (ProbeMode::Riscv, ProbeMode::Dap) => {
            let mut link = match WchLink::open(&entry.dev) {
                Ok(l) => l,
                Err(e) => return fail(cli, CMD, ErrorKind::DeviceOpenFailed, e.to_string(), None),
            };
            match link.probe_info() {
                Ok(info) if info.variant == wchlink::Variant::LinkE => {}
                Ok(_) => {
                    return fail(
                        cli,
                        CMD,
                        ErrorKind::CapabilityUnsupported,
                        "mode switch is only supported on a WCH-LinkE",
                        None,
                    );
                }
                Err(e) => return fail(cli, CMD, ErrorKind::DeviceOpenFailed, e.to_string(), None),
            }
            let _ = link.switch_to_dap();
        }
        (ProbeMode::Dap, ProbeMode::Riscv) => {
            // The DAP-mode device (PID 0x8012) takes `81 ff 01 52` on interface 0's OUT endpoint
            // 0x02 (its bulk IN is 0x83).
            let mut iface = match entry.dev.open_interface(0, 0x02, 0x83) {
                Ok(i) => i,
                Err(e) => return fail(cli, CMD, ErrorKind::DeviceOpenFailed, e.to_string(), None),
            };
            let frame = ch32rv_wchlink::Request::mode_to_riscv().frame();
            let _ = iface.write(&frame, Duration::from_millis(1000));
        }
        _ => {
            return fail(
                cli,
                CMD,
                ErrorKind::CapabilityUnsupported,
                format!(
                    "a probe in {} mode cannot be switched to {target_str} mode",
                    mode_str(entry.mode)
                ),
                Some("ch32rv switches a WCH-LinkE between riscv and dap mode only"),
            );
        }
    }
    // Wait for the probe to re-enumerate in the new mode (same serial, new PID). Under usbipd the
    // new PID is not auto-forwarded to the VM, so not reappearing here is not necessarily a failure.
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    let mut seen = None;
    while std::time::Instant::now() < deadline {
        if let Ok(devs) = wch_devices()
            && let Some(e) = devs
                .iter()
                .find(|e| e.dev.serial().map(str::to_owned) == serial)
        {
            seen = Some(e.mode);
            if e.mode == target {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    if seen == Some(target) {
        if cli.json {
            let mut env = ResultEnvelope::success(CMD);
            env.result = Some(serde_json::json!({ "mode": target_str, "changed": true }));
            return crate::print_envelope(&env);
        }
        println!("switched to {target_str} mode");
        return ExitCode::SUCCESS;
    }
    // Switch command sent and the device left; it is re-enumerating but not visible here yet.
    if cli.json {
        let mut env = ResultEnvelope::success(CMD);
        env.result = Some(serde_json::json!({
            "mode": target_str, "changed": true, "reenumerating": true,
        }));
        crate::print_envelope(&env)
    } else {
        eprintln!(
            "sent mode switch to {target_str}; the probe is re-enumerating (new USB PID). \
             If it does not reappear, re-plug it (under usbipd, attach the new PID to the VM)."
        );
        ExitCode::SUCCESS
    }
}

/// `probe power 3v3|5v <on|off>` / `probe power cycle` — control the WCH-LinkE target-power output.
/// WCH-LinkE only (the CH549 Link has no power output, fails closed).
pub fn power(cli: &Cli, cmd: &crate::args::PowerCmd) -> ExitCode {
    use crate::args::{PowerCmd, SwitchState};
    const CMD: &str = "probe.power";
    let entry = match select_entry(cli, CMD) {
        Ok(e) => e,
        Err(c) => return c,
    };
    let mut link = match WchLink::open(&entry.dev) {
        Ok(l) => l,
        Err(e) => return fail(cli, CMD, ErrorKind::DeviceOpenFailed, e.to_string(), None),
    };
    match link.probe_info() {
        Ok(info) if info.variant == wchlink::Variant::LinkE => {}
        Ok(_) => {
            return fail(
                cli,
                CMD,
                ErrorKind::CapabilityUnsupported,
                "power output is only available on a WCH-LinkE",
                None,
            );
        }
        Err(e) => return fail(cli, CMD, ErrorKind::DeviceOpenFailed, e.to_string(), None),
    }
    let (desc, json, result) = match cmd {
        PowerCmd::V3v3 { state } => {
            let on = matches!(state, SwitchState::On);
            (
                format!("3v3 {}", if on { "on" } else { "off" }),
                serde_json::json!({ "rail": "3v3", "on": on }),
                link.set_power(false, on),
            )
        }
        PowerCmd::V5 { state } => {
            let on = matches!(state, SwitchState::On);
            (
                format!("5v {}", if on { "on" } else { "off" }),
                serde_json::json!({ "rail": "5v", "on": on }),
                link.set_power(true, on),
            )
        }
        PowerCmd::Cycle { off_ms } => {
            // Cycle the 3.3V rail: off, wait, on.
            let r = match link.set_power(false, false) {
                Ok(()) => {
                    std::thread::sleep(Duration::from_millis(*off_ms));
                    link.set_power(false, true)
                }
                Err(e) => Err(e),
            };
            (
                format!("cycle 3v3 (off {off_ms}ms)"),
                serde_json::json!({ "rail": "3v3", "on": true, "cycled": true, "off_ms": off_ms }),
                r,
            )
        }
    };
    // en: The probe accepts every SetPower, but on a WCH-LinkE fw 2.22 the 3V3 output measured
    // 3.24 V after `3v3 off` and after `5v off` alike (wch-protocols pc-to-link §7), and probe-powered targets
    // kept running (pc-to-link §7). Say so on every "off": the acknowledgement is not evidence.
    // ja: probe はどの SetPower も受理するが、LinkE fw 2.22 は `3v3 off` の後も 3V3 が 3.24 V のまま
    // だった(pc-to-link §7)。受理は証拠にならないので、off のたびに伝える。
    let turns_off = match cmd {
        PowerCmd::V3v3 { state } | PowerCmd::V5 { state } => matches!(state, SwitchState::Off),
        PowerCmd::Cycle { .. } => true,
    };
    let mut warnings = Vec::new();
    if turns_off {
        warnings.push(ch32rv_contract::Warning {
            code: "power-off-unverified".to_owned(),
            msg: "the probe accepted the command, but the output may not have switched off: a WCH-LinkE (fw 2.22) was measured still supplying 3.24 V on 3V3 after `3v3 off`, and probe-powered targets kept running".to_owned(),
        });
    }
    match result {
        Ok(()) => {
            if cli.json {
                let mut env = ResultEnvelope::success(CMD);
                env.warnings = warnings;
                env.result = Some(json);
                crate::print_envelope(&env)
            } else {
                for w in &warnings {
                    eprintln!("warning[{}]: {}", w.code, w.msg);
                }
                println!("power: {desc}");
                ExitCode::SUCCESS
            }
        }
        Err(e) => fail(cli, CMD, ErrorKind::TransferFailed, e.to_string(), None),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::panic)]
    use super::*;

    const LINKE_APP: &str = "acff78ad06feea305f341081c7ba166f9b4e90028dcfda0b11dde58624201e3b";
    const LINKE_APP_IAP: &str = "0574b481202829b5498d09ceb2d95790f21a731765d61bda270d6a1a56a6d535";
    const LINKE_V307_APP: &str = "79ab25a5b3b4f10ac6424721d756035c55de20bb3779d599ac76037e809a44d7";
    const LINKE_APP_222: &str = "9c1cd70565ee339409f8bf1f9e466ed0495e0e903fab4fd1044ac55ceb5d6695";
    const LINKE_IAP_NO_VERSION: &str =
        "79ceda291bf4d43981e320298ee2bff65e0923700950036af4f326e912363ba9";
    const LINKW_APP: &str = "5c59f42e7d14b4681de89e35860a36915a89a099fdafedba236c622d84152bc8";

    #[test]
    fn a_probe_is_known_again_by_its_port_or_serial() {
        let ours = |port: Option<&str>, serial: Option<&str>| Comeback {
            port: port.map(str::to_owned),
            serial: serial.map(str::to_owned),
            others: vec!["1-2".into(), "1-addr7".into()],
        };
        let dev = |t: &str, s: Option<&str>| (t.to_owned(), s.map(str::to_owned));
        let known = ours(Some("1-1"), Some("A"));
        assert_eq!(
            known.pick(&[dev("1-2", Some("B")), dev("1-1", None)]),
            Some(1)
        );
        // Another probe that is the only one in that mode is not ours, new or not.
        assert_eq!(known.pick(&[dev("1-2", Some("B"))]), None);
        assert_eq!(known.pick(&[dev("1-3", None)]), None);
        // Back in another port (usbipd): by its serial.
        assert_eq!(
            known.pick(&[dev("1-2", Some("B")), dev("1-4", Some("A"))]),
            Some(1)
        );
        // No port chain: the one that was not there before, if there is only one.
        let unknown = ours(None, None);
        assert_eq!(
            unknown.pick(&[dev("1-addr7", None), dev("1-addr9", None)]),
            Some(1)
        );
        assert_eq!(unknown.pick(&[dev("1-addr7", None)]), None);
        assert_eq!(
            unknown.pick(&[dev("1-addr8", None), dev("1-addr9", None)]),
            None
        );
        assert_eq!(unknown.pick(&[]), None);
    }

    #[test]
    fn image_check_cases() {
        use wchlink::Variant;
        let row = |sha: &str| ch32rv_target::link_firmware(sha);
        assert_eq!(
            check_image(None, Some(Variant::LinkE)),
            ImageCheck::Unlisted
        );
        assert!(matches!(
            check_image(row(LINKE_APP), Some(Variant::LinkE)),
            ImageCheck::Matches(f) if f.file == "FIRMWARE_CH32V305.bin"
        ));
        assert!(matches!(
            check_image(row(LINKE_APP), None),
            ImageCheck::ModelUnknown(f) if f.device == "WCH-LinkE"
        ));
        match check_image(row(LINKE_APP_IAP), None) {
            ImageCheck::Refuse(msg, hint) => {
                assert!(msg.contains("WCH-LinkE-APP-IAP.bin"), "{msg}");
                assert!(hint.contains("FIRMWARE_CH32V305.bin"), "{hint}");
            }
            other => panic!("{other:?}"),
        }
        // The early WCH-LinkE on a CH32V307: known, but never written to today's LinkE.
        match check_image(row(LINKE_V307_APP), Some(Variant::LinkE)) {
            ImageCheck::Refuse(msg, hint) => {
                assert!(msg.contains("WCH-LinkE on CH32V307 2.4"), "{msg}");
                assert!(hint.contains("FIRMWARE_CH32V305.bin"), "{hint}");
            }
            other => panic!("{other:?}"),
        }
        // A former WCH-LinkUtility image (2.22) is known and matches.
        assert!(matches!(
            check_image(row(LINKE_APP_222), Some(Variant::LinkE)),
            ImageCheck::Matches(f) if f.version == "2.22"
        ));
        // A row whose version the data does not know reads `?`.
        let Some(f) = row(LINKE_IAP_NO_VERSION) else {
            panic!("the MRS 2.2.0 WCH-LinkE-APP-IAP.bin is not known");
        };
        assert_eq!(image_what(&f), "WCH-LinkE on CH32V305 ?");
        match check_image(row(LINKW_APP), Some(Variant::LinkE)) {
            ImageCheck::Refuse(msg, hint) => {
                assert!(msg.contains("FIRMWARE_CH32V208.bin"), "{msg}");
                assert!(hint.contains("FIRMWARE_CH32V305.bin"), "{hint}");
            }
            other => panic!("{other:?}"),
        }
    }
}
