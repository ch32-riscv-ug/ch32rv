//! en: Offline replay integration test. Runs the CLI against committed capture fixtures (no
//! hardware) and checks it reproduces the recorded exchange, so the wchlink/dmi protocol layers
//! and the replay engine are regression-tested in CI without a probe. Regenerate a fixture with
//! `ch32rv <cmd> --capture <file>` on real hardware (docs/cli.ja.md §3.7).
//! ja: offline replay 統合テスト。committed の capture fixture に対して CLI を動かし(HW 無し)、
//! 記録された交換を再現できるか確認する。probe 無しで CI 回帰できる。

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::process::Command;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_ch32rv")
}

fn fixture(name: &str) -> String {
    format!(
        "{}/../tests/fixtures/replay/{name}",
        env!("CARGO_MANIFEST_DIR")
    )
}

/// An input firmware fixture (under tests/fixtures/, not tests/fixtures/replay/).
fn input(name: &str) -> String {
    format!("{}/../tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"))
}

#[test]
fn target_info_replays_identically() {
    let out = Command::new(bin())
        .args([
            "target",
            "info",
            "--json",
            "--replay",
            &fixture("target-info-v307.ndjson"),
        ])
        .output()
        .expect("run ch32rv");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "exit failure; stderr: {stderr}");
    // The recorded V307 exchange resolves to the exact chip / SKU / flash size, offline.
    assert!(
        stdout.contains(r#""chip_id":"0x30700528""#),
        "stdout: {stdout}"
    );
    assert!(
        stdout.contains(r#""sku":"CH32V307VCT6""#),
        "stdout: {stdout}"
    );
    assert!(
        stdout.contains(r#""flash_bytes":294912"#),
        "stdout: {stdout}"
    );
    // A faithful replay must not warn about divergence.
    assert!(
        !stderr.contains("diverged"),
        "unexpected divergence: {stderr}"
    );
}

#[test]
fn probe_info_replays() {
    let out = Command::new(bin())
        .args([
            "probe",
            "info",
            "--json",
            "--replay",
            &fixture("probe-info-v307.ndjson"),
        ])
        .output()
        .expect("run ch32rv");
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("38EF8F06BDC2"), "stdout: {stdout}");
}

#[test]
fn replay_without_device_line_errors() {
    let tmp = std::env::temp_dir().join("ch32rv_replay_nodev.ndjson");
    std::fs::write(&tmp, "{\"_meta\":{\"format\":1}}\n").unwrap();
    let out = Command::new(bin())
        .args(["target", "info", "--replay"])
        .arg(&tmp)
        .output()
        .expect("run ch32rv");
    assert_eq!(out.status.code(), Some(2)); // usage error
    assert!(String::from_utf8_lossy(&out.stderr).contains("_device"));
    let _ = std::fs::remove_file(&tmp);
}

#[test]
fn flash_round_trip_replays() {
    // The whole flash protocol (the FLASH_CTLR check, stub upload, chip erase, program, readback
    // verify, reset, confirm-run) replays offline from a CH32V203 capture - no probe, no writes to
    // hardware. The capture erased the chip, so the replay asks for it.
    let out = Command::new(bin())
        .args([
            "flash",
            &input("runtest-ch32v203.bin"),
            "--erase",
            "chip",
            "--confirm-run",
            "pc",
            "--replay",
            &fixture("flash-v203.ndjson"),
        ])
        .output()
        .expect("run ch32rv");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "exit failure; stderr: {stderr}");
    assert!(stdout.contains("readback matches"), "stdout: {stdout}");
    assert!(stdout.contains("running: yes"), "stdout: {stdout}");
    assert!(
        !stderr.contains("diverged"),
        "unexpected divergence: {stderr}"
    );
}

#[test]
fn v103_keep_store_erases_first_and_keeps_the_links_program_buffer() {
    // CH32V103's stub does not erase what it writes, and its Link uses the program buffer it
    // loaded at attach: the default keep-store erases the covered pages over DMI, attaches again
    // and then runs the stub (LinkE 2.12 + V103R8T6 capture). The whole exchange, the FLASH_CTLR
    // check putting PROGBUF back included, must replay as recorded.
    let out = Command::new(bin())
        .args([
            "flash",
            &input("runtest-ch32v103.bin"),
            "--progress",
            "ndjson",
            "--replay",
            &fixture("flash-v103-keep-store.ndjson"),
        ])
        .output()
        .expect("run ch32rv");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "exit failure; stderr: {stderr}");
    assert!(stdout.contains("readback matches"), "stdout: {stdout}");
    assert!(
        stderr.contains(r#"{"ev":"phase","name":"erase","total":8}"#),
        "no DMI pre-erase of the 8 covered pages; stderr: {stderr}"
    );
    assert!(
        !stderr.contains("diverged"),
        "unexpected divergence: {stderr}"
    );
}

#[test]
fn v003_keep_store_leaves_the_program_buffer_to_the_stub() {
    // CH32V003's stub erases the pages it writes only when the FLASH_CTLR check left its own
    // instructions in PROGBUF0/1: with the Link's put back it times out (0.27.0). The default
    // keep-store runs the stub with no DMI pre-erase (LinkE 2.22 + V003F4P6 capture, flash
    // already programmed), and the whole exchange must replay as recorded.
    let out = Command::new(bin())
        .args([
            "flash",
            &input("runtest-ch32v003.bin"),
            "--progress",
            "ndjson",
            "--replay",
            &fixture("flash-v003-keep-store.ndjson"),
        ])
        .output()
        .expect("run ch32rv");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "exit failure; stderr: {stderr}");
    assert!(stdout.contains("readback matches"), "stdout: {stdout}");
    assert!(
        !stderr.contains(r#""name":"erase""#),
        "a DMI pre-erase on a stub that erases; stderr: {stderr}"
    );
    assert!(
        !stderr.contains("diverged"),
        "unexpected divergence: {stderr}"
    );
}

#[test]
fn flash_erase_none_is_refused_on_the_stub_path() {
    // V20x's stub erases every page it writes: `--erase none` is refused (exit 24) once the
    // attach shows that family, before anything is erased or written.
    let out = Command::new(bin())
        .args([
            "--json",
            "flash",
            &input("runtest-ch32v203.bin"),
            "--erase",
            "none",
            "--replay",
            &fixture("flash-v203.ndjson"),
        ])
        .output()
        .expect("run ch32rv");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(24), "stdout: {stdout}");
    assert!(stdout.contains("--erase none"), "stdout: {stdout}");
}

#[test]
fn hid_boot_flash_replays() {
    let out = Command::new(bin())
        .args([
            "boot",
            "hid",
            "flash",
            &input("runtest-ch32v003.bin"),
            "--replay",
            &fixture("hid-flash-v003.ndjson"),
            "--progress",
            "none",
        ])
        .output()
        .expect("run ch32rv");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "exit failure; stderr: {stderr}");
    assert!(
        stdout.contains("11 page(s) of 64 B changed"),
        "stdout: {stdout}"
    );
    assert!(stdout.contains("verified"), "stdout: {stdout}");
    assert!(
        !stderr.contains("diverged"),
        "unexpected divergence: {stderr}"
    );
}

/// en: rv003usb's own bootloader (1209:b003) on a CH32V006, the image already there: reports cut at
/// their end marker, and each page told by the part's CRC-32 (`stubs/crc32.S`), none written.
/// ja: CH32V006 の rv003usb の bootloader で、既に入っている image: 印で切った報告と、石の上の
/// CRC-32 で全ページ一致(書かない)。
#[test]
fn hid_boot_flash_v006_checks_pages_by_crc() {
    let out = Command::new(bin())
        .args([
            "boot",
            "hid",
            "flash",
            &input("softusb-echo-ch32v006.bin"),
            "--replay",
            &fixture("hid-flash-v006.ndjson"),
            "--progress",
            "none",
        ])
        .output()
        .expect("run ch32rv");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "exit failure; stderr: {stderr}");
    assert!(
        stdout.contains("0 page(s) of 256 B changed"),
        "stdout: {stdout}"
    );
    assert!(
        !stderr.contains("diverged"),
        "unexpected divergence: {stderr}"
    );
}

/// `name` with the chip id bytes `from` changed to `to`: a chip the DB does not list.
fn with_chip_id(name: &str, from: &str, to: &str) -> std::path::PathBuf {
    let text = std::fs::read_to_string(fixture(name)).expect("fixture");
    assert!(text.contains(from), "{from} is not in {name}");
    let path = std::env::temp_dir().join(format!("ch32rv-{}-{to}-{name}", std::process::id()));
    std::fs::write(&path, text.replace(from, to)).expect("write the changed fixture");
    path
}

/// en: The recording of a CH32V006 with other chip ids: one of the CH32M007 series that is not in
/// the DB goes by its family's 256-byte pages; one of no known family is refused before a write,
/// unless `--chip` says what the chip is.
/// ja: V006 の記録の chip id を変えて: DB に無い CH32M007 系列の ID は family の 256 バイトの
/// ページで。どの family でもない ID は書く前に断り、`--chip` があればそれに従う。
#[test]
fn hid_boot_flash_with_an_unlisted_chip_id() {
    let run = |to: &str, chip: &[&str]| {
        let path = with_chip_id("hid-flash-v006.ndjson", "20066200", to);
        let out = Command::new(bin())
            .args(["boot", "hid", "flash", &input("softusb-echo-ch32v006.bin")])
            .args(["--allow-other-chip", "--progress", "none", "--replay"])
            .arg(&path)
            .args(chip)
            .output()
            .expect("run ch32rv");
        let _ = std::fs::remove_file(&path);
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    // 0x00770820, 0x12345678.
    let (ok, stdout, stderr) = run("20087700", &[]);
    assert!(
        ok && stdout.contains("0 page(s) of 256 B changed"),
        "{stdout}{stderr}"
    );
    let (ok, stdout, stderr) = run("78563412", &[]);
    assert!(
        !ok && stderr.contains("id 0x12345678, which belongs to no chip family"),
        "{stdout}{stderr}"
    );
    let (ok, stdout, stderr) = run("78563412", &["--chip", "CH32V006"]);
    assert!(
        ok && stdout.contains("0 page(s) of 256 B changed"),
        "{stdout}{stderr}"
    );
}

/// An unlisted id of the CH32V307 series over a WCH-Link: the family, and no part or RAM size.
#[test]
fn target_info_with_an_unlisted_chip_id() {
    let path = with_chip_id("target-info-v307.ndjson", "30700528", "307e0528");
    let out = Command::new(bin())
        .args(["target", "info", "--json", "--replay"])
        .arg(&path)
        .output()
        .expect("run ch32rv");
    let _ = std::fs::remove_file(&path);
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("JSON");
    assert_eq!(v["target"]["family"], "CH32V307", "{v}");
    assert_eq!(v["target"]["sku"], serde_json::Value::Null, "{v}");
    assert_eq!(v["result"]["identification"], "unregistered", "{v}");
    assert_eq!(v["result"]["sram_bytes"], serde_json::Value::Null, "{v}");
    assert_eq!(v["warnings"][0]["code"], "sku-unknown", "{v}");
}

#[test]
fn read_replays() {
    let out = Command::new(bin())
        .args([
            "read",
            "--range",
            "0x08000000+64",
            "--format",
            "hex-dump",
            "-o",
            "-",
            "--replay",
            &fixture("read-v307.ndjson"),
        ])
        .output()
        .expect("run ch32rv");
    assert!(out.status.success());
    // The hex dump starts at the flash base.
    assert!(String::from_utf8_lossy(&out.stdout).contains("08000000"));
}

#[test]
fn run_semihosting_replays() {
    // The whole `run --exit-on semihosting` path replays offline from a CH32V203 capture: flash the
    // image, reset, resume, the dmdata output decode, and the semihosting host that recognises the
    // slli/ebreak/srai sequence, services SYS_WRITE0, and reports SYS_EXIT's code. Deterministic
    // because the recording ends on the target's own exit, not a timeout. The capture flashed, so
    // the replay must too (no --no-flash, or the recorded program transfers desync).
    let out = Command::new(bin())
        .args([
            "run",
            &input("semihosting.bin"),
            "--exit-on",
            "semihosting",
            "--replay",
            &fixture("run-semihosting-v203.ndjson"),
        ])
        .output()
        .expect("run ch32rv");
    let stderr = String::from_utf8_lossy(&out.stderr);
    // The fixture's program exits 42 via SYS_EXIT_EXTENDED: the tool says target-exit (60) and
    // names the target's code (docs/freeze-decisions.ja.md §6), not 42 as the process's code.
    assert_eq!(out.status.code(), Some(60), "stderr: {stderr}");
    assert!(stderr.contains("exited with code 42"), "stderr: {stderr}");
    // SYS_WRITE0 output is a runtime-output stream, so in human mode it lands on stdout.
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("hello from semihosting"),
        "stdout: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        !stderr.contains("diverged"),
        "unexpected divergence: {stderr}"
    );
}

#[test]
fn target_info_replays_across_families() {
    // Different chip families / probe variants all resolve their SKU offline from a recorded attach.
    for (fx, sku) in [
        ("target-info-v307.ndjson", "CH32V307VCT6"),
        ("target-info-v003.ndjson", "CH32V003F4P6"), // RV32EC part
        ("target-info-v103.ndjson", "CH32V103R8T6"), // via the CH549 Link
        ("target-info-v205.ndjson", "CH32V205RCT6"), // measured LinkE 2.22, family 0xce
        ("target-info-x315.ndjson", "CH32X315MCU6"), // measured LinkE 2.22, family 0xe6
    ] {
        let out = Command::new(bin())
            .args(["target", "info", "--json", "--replay", &fixture(fx)])
            .output()
            .expect("run ch32rv");
        assert!(
            out.status.success(),
            "{fx}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            String::from_utf8_lossy(&out.stdout).contains(sku),
            "{fx}: expected {sku}"
        );
    }
}

#[test]
fn unregistered_target_still_reports_its_signature_and_connection() {
    for json in [false, true] {
        let mut cmd = Command::new(bin());
        cmd.args([
            "target",
            "info",
            "--replay",
            &fixture("target-info-unknown.ndjson"),
        ]);
        if json {
            cmd.arg("--json");
        }
        let out = cmd.output().expect("run ch32rv");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{stderr}");
        assert!(!stderr.contains("diverged"), "{stderr}");
        if json {
            let v: serde_json::Value = common::envelope(&out.stdout);
            assert_eq!(v["result"]["connection"], "connected");
            assert_eq!(v["result"]["identification"], "unregistered");
            assert_eq!(v["result"]["family_byte"], "0x77");
            assert_eq!(v["target"]["chip_id"], "0xdeadbeef");
            assert_eq!(v["target"]["flash_bytes"], 262144);
            assert_eq!(v["target"]["uid"], "0fb8abcd77d2bc4d");
            assert!(v["target"]["sku"].is_null());
            assert_eq!(v["warnings"][0]["code"], "family-unknown");
            assert_eq!(v["warnings"][1]["code"], "sku-unknown");
        } else {
            for s in [
                "connected (unregistered)",
                "0x77",
                "0xdeadbeef",
                "256 KiB",
                "0fb8abcd77d2bc4d",
            ] {
                assert!(stdout.contains(s), "missing {s}: {stdout}");
            }
            assert!(stderr.contains("not a connection failure"), "{stderr}");
        }
    }
}

#[test]
fn v205_registration_exposes_delivered_and_measured_evidence() {
    let out = Command::new(bin())
        .args([
            "target",
            "info",
            "--json",
            "--replay",
            &fixture("target-info-v205.ndjson"),
        ])
        .output()
        .expect("run ch32rv");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: serde_json::Value = common::envelope(&out.stdout);
    assert_eq!(v["target"]["family"], "CH32V205");
    assert_eq!(v["target"]["sku"], "CH32V205RCT6");
    assert_eq!(v["target"]["verified"], true);
    assert_eq!(v["target"]["provisional"], false);
    assert_eq!(v["result"]["identification"], "identified");
    assert_eq!(v["result"]["family_byte"], "0xce");
    assert_eq!(v["result"]["silicon_revision"], 1);
    assert_eq!(v["result"]["sram_bytes"], 32768);
    assert_eq!(v["result"]["debug_wiring"]["swdio"], "PA13");
    assert!(
        v["warnings"]
            .as_array()
            .is_none_or(|warnings| warnings.iter().all(|w| w["code"] != "sku-provisional"))
    );
}

#[test]
fn x315_erased_capacity_uses_db_and_retains_raw_response() {
    let out = Command::new(bin())
        .args([
            "target",
            "info",
            "--json",
            "--replay",
            &fixture("target-info-x315.ndjson"),
        ])
        .output()
        .expect("run ch32rv");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: serde_json::Value = common::envelope(&out.stdout);
    assert_eq!(v["target"]["family"], "CH32X315");
    assert_eq!(v["target"]["sku"], "CH32X315MCU6");
    assert_eq!(v["target"]["verified"], true);
    assert_eq!(v["target"]["provisional"], false);
    assert_eq!(v["target"]["flash_bytes"], 196608);
    assert_eq!(v["target"]["uid"], "36a0abcd9eb5bc48");
    assert_eq!(v["result"]["family_byte"], "0xe6");
    assert_eq!(v["result"]["sram_bytes"], 65536);
    assert_eq!(v["result"]["flash_capacity_raw"], "0xe339");
    assert_eq!(v["result"]["flash_capacity_source"], "db");
    // The DB fills the size in, so there is nothing to warn about.
    assert!(
        !v["warnings"]
            .as_array()
            .is_some_and(|a| a.iter().any(|w| w["code"] == "flash-capacity-unavailable"))
    );

    let out = Command::new(bin())
        .args([
            "target",
            "info",
            "--replay",
            &fixture("target-info-x315.ndjson"),
        ])
        .output()
        .expect("run ch32rv");
    assert!(out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("192 KiB (DB; probe capacity unavailable)")
    );
}

/// en: CH32X035F8U6's factory bootloader (BTVER 2.60, `1a86:55e0`), entered over RVSWD on
/// 2026-10-13: Identify and ReadConfig decode offline to the chip, UID and config bytes.
/// ja: CH32X035F8U6 の factory bootloader の Identify / ReadConfig を offline で解く。
#[test]
fn isp_info_replays() {
    let out = Command::new(bin())
        .args([
            "--json",
            "--replay",
            &fixture("isp-info-x035.ndjson"),
            "isp",
            "info",
        ])
        .output()
        .expect("run ch32rv");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stderr: {stderr}");
    for want in [
        r#""chip_id":"0x5e""#,
        r#""device_type":"0x23""#,
        r#""series":"CH32X03x""#,
        r#""btver":"2.60""#,
        r#""uid":"cdab16c05cbc3f28""#,
        r#""config":"a55a1fe0ff00ff00ffffffff""#,
        r#""read_protected":false"#,
        r#""flash_bytes":63488"#,
    ] {
        assert!(stdout.contains(want), "missing {want}: {stdout}");
    }
    assert!(!stderr.contains("diverged"), "stderr: {stderr}");
}

/// en: `--device` naming an application that is gone - the IDE keeps the application's port
/// selected once the chip is already in its bootloader - takes the one ISP device present, as
/// without `--device`, whatever `--entry`; a malformed address still stops (exit 2).
/// ja: 居ないアプリの `--device`(IDE はチップが bootloader に入った後もアプリの port を選んだまま)は、
/// `--device` 無しと同じに唯一の ISP device を使う。形の誤りは止める。
#[test]
fn isp_device_of_an_application_gone_takes_the_isp_device() {
    let run = |device: &str, entry: &str| {
        Command::new(bin())
            .args([
                "--replay",
                &fixture("isp-info-x035.ndjson"),
                "isp",
                "info",
                "--entry",
                entry,
                "--device",
                device,
            ])
            .output()
            .expect("run ch32rv")
    };
    for device in [
        "/dev/ch32rv-no-such-tty",
        "ch32rv-app://NO-SUCH-APP",
        "1234:5678",
    ] {
        for entry in ["auto", "dfu-detach", "touch1200", "none"] {
            let out = run(device, entry);
            assert!(
                out.status.success(),
                "{device} {entry}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(String::from_utf8_lossy(&out.stdout).contains("2.60"));
        }
    }
    for device in ["usb:3-1", "hid://3-1", "ch32rv-hid://3-1", "zz"] {
        assert_eq!(run(device, "auto").status.code(), Some(2), "{device}");
    }
}

/// en: The same bootloader taking `pattern-4k.bin`: key, erase (8 sectors), 74 Program chunks
/// plus the closing empty one, 74 Verify chunks, and IspEnd with its answer read. Replay checks
/// every OUT byte against the recording, so the XOR key and framing are pinned.
/// ja: 同じ bootloader へ pattern-4k.bin を書く往復。replay は OUT を 1 byte ずつ照合する。
#[test]
fn isp_flash_replays() {
    let out = Command::new(bin())
        .args([
            "--json",
            "--replay",
            &fixture("isp-flash-x035.ndjson"),
            "isp",
            "flash",
            &input("pattern-4k.bin"),
        ])
        .output()
        .expect("run ch32rv");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stderr: {stderr}");
    assert!(stdout.contains(r#""programmer":"isp""#), "stdout: {stdout}");
    assert!(stdout.contains(r#""verified":true"#), "stdout: {stdout}");
    assert!(stdout.contains(r#""erased_sectors":8"#), "stdout: {stdout}");
    assert!(!stderr.contains("diverged"), "stderr: {stderr}");
}

/// en: `isp config set data0=0x5a data1=7` on the same bootloader: WriteConfig carries the 12
/// bytes with the complements recomputed (`5a a5 07 f8`), and the read-back matches.
/// ja: WriteConfig は補数を計算し直した 12 byte を送り、読み直しが一致する。
#[test]
fn isp_config_set_replays() {
    let out = Command::new(bin())
        .args([
            "--json",
            "--replay",
            &fixture("isp-config-set-x035.ndjson"),
            "isp",
            "config",
            "set",
            "data0=0x5a",
            "data1=7",
        ])
        .output()
        .expect("run ch32rv");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stderr: {stderr}");
    let v: serde_json::Value = serde_json::from_str(stdout.trim()).expect("json");
    let o = &v["result"]["options"];
    assert_eq!(o["data0"], serde_json::json!({"value": "0x5a", "raw": 90}));
    assert_eq!(o["data1"], serde_json::json!({"value": "0x07", "raw": 7}));
    // en: X035's USER byte 0x1f in the EVT vocabulary. ja: X035 の USER 0x1f を EVT の語彙で。
    assert_eq!(
        o["stop-reset"],
        serde_json::json!({"value": "off", "raw": 1})
    );
    assert_eq!(
        o["reset-pin"],
        serde_json::json!({"value": "off", "raw": 3})
    );
    assert_eq!(v["result"]["db_family"], "CH32X035");
    assert!(stdout.contains(r#""changed":true"#), "stdout: {stdout}");
    assert!(!stderr.contains("diverged"), "stderr: {stderr}");
}
