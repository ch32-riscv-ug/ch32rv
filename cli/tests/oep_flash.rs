//! en: `ch32rv flash` end to end on an OEP probe: the spec side's fake probe (oep-client-python
//! `virtual_bench_serve`) with ch32rv's loader played by `crates/oep/tests/virtual_bench/loader_hook.py`, over TCP
//! (`--probe oep://<unit>?via=tcp:<host>:<port>`) and over its pty (`--probe <pty>`, the serial path with the single-serial
//! lock rule). The locked virtual backend is required.
//! ja: OEP の probe での `ch32rv flash` を端から端まで(偽の probe、TCP と pty)。
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;
#[path = "../../crates/oep/tests/virtual_bench/uv.rs"]
mod uv;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};

struct Fake {
    child: Child,
    at: String,
    unit: String,
}

impl Drop for Fake {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn fake(args: &[&str]) -> Option<Fake> {
    let dir = uv::client_dir()?;
    let hook = root().join("crates/oep/tests/virtual_bench/loader_hook.py:loader");
    // en: A unit id of its own per virtual probe: ch32rv keys a TCP probe's broker by unit id (one
    // owner per probe), and tests running at once must not meet each other's probe as one.
    // ja: virtual probe ごとに別の unit id(TCP の probe のブローカーは unit id が key)。
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let unit = format!(
        "{:08x}{:04x}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    let mut child = uv::uv_run(&dir)
        .args(["python", "-m", "oep_client.virtual_bench_serve"])
        .args(args)
        .args(["--unit-id", &unit])
        .arg("--run-hook")
        .arg(&hook)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("failed to launch the required virtual probe");
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    Some(Fake {
        child,
        at: line.trim().to_owned(),
        unit,
    })
}

fn flash(probe: &str) -> serde_json::Value {
    let out = uv::with_runtime(Command::new(env!("CARGO_BIN_EXE_ch32rv")))
        .arg("flash")
        .arg(root().join("tests/fixtures/runtest-ch32v203.bin"))
        .args([
            "--probe",
            probe,
            "--json",
            "--non-interactive",
            "--progress",
            "none",
        ])
        .output()
        .unwrap();
    let v: serde_json::Value = common::envelope(&out.stdout);
    assert!(out.status.success(), "{v}");
    v
}

// The fake reports a CH32V203's chip id, so the DB resolves the family (not a family byte).
const V203: &str = "0x20310500";

#[test]
fn flash_over_tcp() {
    let Some(f) = fake(&["--tcp", "0", "--framing", "length", "--target-id", V203]) else {
        return;
    };
    let port = f.at.strip_prefix("PORT ").unwrap();
    let v = flash(&format!("oep://{}/x035?via=tcp:127.0.0.1:{port}", f.unit));
    let fl = &v["result"]["flash"];
    assert_eq!(fl["programmer"], "oep-loader");
    assert_eq!(fl["family"], "CH32V20x");
    assert_eq!(fl["chip_id"], V203);
    assert_eq!(fl["bytes"], 852);
    assert_eq!(fl["rewritten"], 0);
    // The default keep-store; a bin names no STORE, so the loader's page erase is all there is.
    assert_eq!(fl["scope"], "keep-store");
    assert_eq!(fl["store"]["method"], "none-present");
}

#[test]
#[cfg_attr(
    windows,
    ignore = "the virtual probe's serial port is a pty (Unix only)"
)]
fn flash_over_the_serial_path() {
    // A UART-bridge probe (no OEP USB device of its own, so its serial port is where it is flashed).
    let Some(f) = fake(&["--pty", "--profile", "esp32-v003", "--target-id", V203]) else {
        return;
    };
    let pty = f.at.strip_prefix("PTY ").unwrap();
    let v = flash(pty);
    assert_eq!(v["result"]["flash"]["family"], "CH32V20x");
}

#[test]
#[cfg_attr(
    windows,
    ignore = "the virtual probe's serial port is a pty (Unix only)"
)]
fn every_route_checks_the_unit_id_the_address_names() {
    // via=tty:<path> and via=tcp:<host>:<port> reach the place the address names, and only it
    // (host guide §5.3): a probe of another unit id there is not used.
    let Some(pty) = fake(&["--pty", "--profile", "esp32-v003", "--target-id", V203]) else {
        return;
    };
    let Some(tcp) = fake(&["--tcp", "0", "--framing", "length", "--target-id", V203]) else {
        return;
    };
    let path = pty.at.strip_prefix("PTY ").unwrap();
    let port = tcp.at.strip_prefix("PORT ").unwrap();
    // The wrong ones first: a broker that lingers after the right one holds the port.
    for wrong in [
        format!("oep://0000ffff0000?via=tty:{path}"),
        format!("oep://0000ffff0001?via=tcp:127.0.0.1:{port}"),
    ] {
        let (ok, v) = flash_raw(&wrong, None);
        assert!(!ok, "{wrong}: {v}");
        let msg = v["error"]["msg"].as_str().unwrap_or_default();
        assert!(msg.contains("not 0000ffff000"), "{wrong}: {v}");
    }
    let v = flash(&format!("oep://{}/v003?via=tty:{path}", pty.unit));
    assert_eq!(v["result"]["flash"]["family"], "CH32V20x");
}

fn flash_raw(probe: &str, chip: Option<&str>) -> (bool, serde_json::Value) {
    let mut cmd = uv::with_runtime(Command::new(env!("CARGO_BIN_EXE_ch32rv")));
    cmd.arg("flash")
        .arg(root().join("tests/fixtures/runtest-ch32v203.bin"))
        .args([
            "--probe",
            probe,
            "--json",
            "--non-interactive",
            "--progress",
            "none",
        ]);
    if let Some(c) = chip {
        cmd.args(["--chip", c]);
    }
    let out = cmd.output().unwrap();
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
    if !v.is_null() {
        common::assert_envelope(&v);
    }
    (out.status.success(), v)
}

#[test]
#[cfg_attr(
    windows,
    ignore = "the virtual probe's serial port is a pty (Unix only)"
)]
fn the_one_named_port_is_used() {
    // The probe keeps no wiring (host guide §5.3): one port named by labels (`bench-a.swdio` /
    // `.swclk` on two pins the host picks, core item `channel.{}.label`; the virtual target answers
    // on GP0 / GP1) is chosen without naming it, and its pins come from them.
    let Some(f) = fake(&[
        "--pty",
        "--profile",
        "rp2350-pins",
        "--label",
        "0=bench-a.swdio",
        "--label",
        "1=bench-a.swclk",
        "--target-id",
        V203,
    ]) else {
        return;
    };
    let probe = f.at.strip_prefix("PTY ").unwrap().to_owned();
    let (ok, v) = flash_raw(&probe, Some("CH32V203C8T6"));
    assert!(ok, "{v}");
    assert_eq!(v["result"]["flash"]["family"], "CH32V20x");
}

#[test]
#[cfg_attr(
    windows,
    ignore = "the virtual probe's serial port is a pty (Unix only)"
)]
fn several_ports_unnamed_stop_with_the_list() {
    // Two ports and the address names neither: stop (no attach to search, host guide §5.3).
    let Some(f) = fake(&[
        "--pty",
        "--profile",
        "rp2350-pins",
        "--label",
        "0=bench-a.swdio",
        "--label",
        "1=bench-a.swclk",
        "--label",
        "2=bench-b.swdio",
        "--label",
        "3=bench-b.swclk",
        "--target-id",
        V203,
    ]) else {
        return;
    };
    let probe = f.at.strip_prefix("PTY ").unwrap().to_owned();
    let (ok, v) = flash_raw(&probe, Some("CH32V20x"));
    assert!(!ok);
    let msg = v["error"]["msg"].as_str().unwrap_or_default();
    assert!(
        msg.contains("2 ports") && msg.contains("bench-a") && msg.contains("bench-b"),
        "{v}"
    );
}

fn run(args: &[&str]) -> (bool, serde_json::Value) {
    let out = uv::with_runtime(Command::new(env!("CARGO_BIN_EXE_ch32rv")))
        .args(args)
        .args(["--json", "--non-interactive"])
        .output()
        .unwrap();
    let v: serde_json::Value = common::envelope(&out.stdout);
    (out.status.success(), v)
}

#[test]
#[cfg_attr(
    windows,
    ignore = "the virtual probe's serial port is a pty (Unix only)"
)]
fn verify_read_reset_and_target_info_on_an_oep_probe() {
    // A UART-bridge probe (no OEP USB device of its own, so its serial port is where it is flashed).
    let Some(f) = fake(&["--pty", "--profile", "esp32-v003", "--target-id", V203]) else {
        return;
    };
    let probe = f.at.strip_prefix("PTY ").unwrap().to_owned();
    let img = root().join("tests/fixtures/runtest-ch32v203.bin");
    let img = img.to_str().unwrap();
    let (ok, v) = run(&["flash", img, "--probe", &probe, "--progress", "none"]);
    assert!(ok, "{v}");

    let (ok, v) = run(&["verify", img, "--probe", &probe]);
    assert!(ok, "{v}");
    assert_eq!(v["result"]["verified"], true);
    // Another image does not match what is on the part.
    let other = root().join("tests/fixtures/runtest-ch32v307.bin");
    let (ok, v) = run(&["verify", other.to_str().unwrap(), "--probe", &probe]);
    assert!(!ok);
    assert_eq!(v["error"]["kind"], "verify-mismatch", "{v}");

    let (ok, v) = run(&["read", "--range", "0x08000000+16", "--probe", &probe]);
    assert!(ok, "{v}");
    let first16: String = std::fs::read(img).unwrap()[..16]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert!(v.to_string().contains(&first16), "{v}");

    let (ok, v) = run(&["reset", "--probe", &probe, "--confirm-run"]);
    assert!(ok, "{v}");
    assert_eq!(v["result"]["running"], true);

    let (ok, v) = run(&["target", "info", "--probe", &probe]);
    assert!(ok, "{v}");
    assert_eq!(v["result"]["target"]["family"], "CH32V20x");
    assert_eq!(v["result"]["target"]["chip_id"], V203);
}

#[test]
#[cfg_attr(
    windows,
    ignore = "the virtual probe's serial port is a pty (Unix only)"
)]
fn a_raw_upload_to_a_probe_not_on_usb_is_not_sent_to_its_oep_address() {
    // A probe on a serial port is sent to its `oep://` address only when it is also on USB as an
    // OEP device (its unit_id is a listed serial, oep-transports §3): the pty fake is not, so the
    // upload is not refused for that (the match itself is unit-tested in oep.rs). The p4-bench
    // profile: its unit_id is no real probe's (the default p4-x035 is the X035 jig's, which may be
    // plugged into the machine running this).
    let Some(f) = fake(&["--pty", "--profile", "p4-bench", "--target-id", V203]) else {
        return;
    };
    let pty = f.at.strip_prefix("PTY ").unwrap();
    let (_, v) = flash_raw(pty, None);
    assert!(
        !v["error"]["msg"]
            .as_str()
            .unwrap_or_default()
            .contains("also on USB"),
        "{v}"
    );
}

#[test]
#[cfg_attr(
    windows,
    ignore = "the virtual probe's serial port is a pty (Unix only)"
)]
fn pins_given_by_role_flash_a_probe_that_names_no_ports() {
    // No labels: `--pins` names the wire's pins by role, and the probe itself is the address.
    let Some(f) = fake(&["--pty", "--profile", "rp2350-pins", "--target-id", V203]) else {
        return;
    };
    let pty = f.at.strip_prefix("PTY ").unwrap();
    let out = uv::with_runtime(Command::new(env!("CARGO_BIN_EXE_ch32rv")))
        .arg("flash")
        .arg(root().join("tests/fixtures/runtest-ch32v203.bin"))
        .args([
            "--probe",
            pty,
            "--pins",
            "swdio=0,swclk=1",
            "--chip",
            "CH32V203C8T6",
            "--json",
            "--non-interactive",
            "--progress",
            "none",
        ])
        .output()
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
    assert!(out.status.success(), "{v}");
    common::assert_envelope(&v);
    assert_eq!(v["result"]["flash"]["family"], "CH32V20x");
}

#[test]
#[cfg_attr(
    windows,
    ignore = "the virtual probe's serial port is a pty (Unix only)"
)]
fn a_wire_the_host_picks_pins_for_without_labels_asks_for_them() {
    // A probe whose wire takes its pins from the host (role_channels: hundreds of pairs) and that
    // names no ports: resolving the address must not scan (an rvswd scan may reset a target,
    // host guide §5.3), so ch32rv stops and says how to name a port.
    let Some(f) = fake(&["--pty", "--profile", "rp2350-pins", "--target-id", V203]) else {
        return;
    };
    let probe = f.at.strip_prefix("PTY ").unwrap().to_owned();
    let (ok, v) = flash_raw(&probe, None);
    assert!(!ok);
    let msg = v["error"]["msg"].as_str().unwrap_or_default();
    assert!(msg.contains("names no ports"), "{v}");
}

#[test]
#[cfg_attr(
    windows,
    ignore = "the virtual probe's serial port is a pty (Unix only)"
)]
fn attach_wait_keeps_trying_and_then_writes() {
    // The virtual target answers on GP0 / GP1 only: on other pins the attach is tried until the
    // time is up, on the right ones the flash goes on at once.
    let Some(f) = fake(&["--pty", "--profile", "rp2350-pins", "--target-id", V203]) else {
        return;
    };
    let probe = f.at.strip_prefix("PTY ").unwrap().to_owned();
    let run = |pins: &str| {
        let t = std::time::Instant::now();
        let out = uv::with_runtime(Command::new(env!("CARGO_BIN_EXE_ch32rv")))
            .arg("flash")
            .arg(root().join("tests/fixtures/runtest-ch32v203.bin"))
            .args(["--probe", &probe, "--pins", pins, "--attach-wait", "3"])
            .args(["--json", "--non-interactive", "--progress", "none"])
            .output()
            .unwrap();
        (
            out.status.success(),
            t.elapsed().as_secs(),
            common::envelope(&out.stdout),
        )
    };
    let (ok, took, v) = run("swdio=2,swclk=3");
    assert!(!ok && took >= 3, "{took} s: {v}");
    assert_eq!(v["error"]["kind"], "transfer-failed", "{v}");
    let (ok, _, v) = run("swdio=0,swclk=1");
    assert!(ok, "{v}");
}

/// The virtual target is a CH32V203: an ELF that says it is built for another chip is not written.
#[test]
fn an_elf_for_another_chip_is_not_written() {
    for (n, chip, written) in [
        ("other", "CH32V407/CH32V407WEU6", false),
        ("series", "CH32V307/ANY", false),
        // The same series, other vectors, and less flash than the image is built for.
        ("part", "CH32V203/CH32V203RBT6", false),
        // The same series, with room and the same vectors.
        ("near", "CH32V203/CH32V203C6T6", true),
        ("same", "CH32V203/CH32V203C8T6", true),
        ("any", "CH32V203/ANY", true),
    ] {
        // One each: the virtual target takes one flash.
        let Some(f) = fake(&["--tcp", "0", "--framing", "length", "--target-id", V203]) else {
            return;
        };
        let port = f.at.strip_prefix("PORT ").unwrap();
        let probe = format!("oep://{}/x035?via=tcp:127.0.0.1:{port}", f.unit);
        let img = common::elf_for(n, chip);
        let (ok, v) = run(&["flash", &img, "--probe", &probe, "--progress", "none"]);
        assert_eq!(ok, written, "{chip}: {v}");
        if !written {
            assert_eq!(v["error"]["kind"], "target-ambiguous", "{chip}: {v}");
            let m = v["error"]["msg"].as_str().unwrap();
            assert!(m.contains("it says so itself"), "{v}");
        }
        let differs = v["warnings"]
            .as_array()
            .is_some_and(|w| w.iter().any(|w| w["code"] == "chip-part-differs"));
        assert_eq!(differs, n == "near", "{chip}: {v}");
        let _ = std::fs::remove_file(img);
    }
}

/// `--chip` goes by the same rule, and an image is checked against the chip with `--chip` too.
#[test]
fn another_part_of_the_series_by_chip() {
    for (n, chip, image, written, warned) in [
        ("near", "CH32V203C6T6", "CH32V203/CH32V203C6T6", true, 1),
        ("large", "CH32V203RBT6", "CH32V203/CH32V203RBT6", false, 0),
        ("series", "CH32V203", "CH32V203/CH32V203RBT6", false, 0),
        ("two", "CH32V203C6T6", "CH32V203/CH32V203G6U6", true, 2),
    ] {
        let Some(f) = fake(&["--tcp", "0", "--framing", "length", "--target-id", V203]) else {
            return;
        };
        let port = f.at.strip_prefix("PORT ").unwrap();
        let probe = format!("oep://{}/x035?via=tcp:127.0.0.1:{port}", f.unit);
        let img = common::elf_for(&format!("chip-{n}"), image);
        let (ok, v) = run(&[
            "flash",
            &img,
            "--probe",
            &probe,
            "--chip",
            chip,
            "--progress",
            "none",
        ]);
        assert_eq!(ok, written, "{n}: {v}");
        if !written {
            assert_eq!(v["error"]["kind"], "target-ambiguous", "{n}: {v}");
        }
        let count = v["warnings"].as_array().map_or(0, |w| {
            w.iter()
                .filter(|w| w["code"] == "chip-part-differs")
                .count()
        });
        assert_eq!(count, warned, "{n}: {v}");
        let _ = std::fs::remove_file(img);
    }
}

/// The same for a .bin, by its mark; one with no mark, or `--allow-other-chip`, is written.
#[test]
fn a_bin_for_another_chip_is_not_written_unless_allowed() {
    for (n, mark, more, written) in [
        ("other", b"V407WEU6", &[][..], false),
        ("same", b"V203C8T6", &[][..], true),
        ("none", &[0; 8], &[][..], true),
        ("allowed", b"V407WEU6", &["--allow-other-chip"][..], true),
    ] {
        let Some(f) = fake(&["--tcp", "0", "--framing", "length", "--target-id", V203]) else {
            return;
        };
        let port = f.at.strip_prefix("PORT ").unwrap();
        let probe = format!("oep://{}/x035?via=tcp:127.0.0.1:{port}", f.unit);
        let img = common::bin_for(n, mark);
        let mut a = vec!["flash", &img, "--probe", &probe, "--progress", "none"];
        a.extend(more);
        let (ok, v) = run(&a);
        assert_eq!(ok, written, "{n}: {v}");
        if !written {
            assert_eq!(v["error"]["kind"], "target-ambiguous", "{n}: {v}");
        }
        let _ = std::fs::remove_file(img);
    }
}
