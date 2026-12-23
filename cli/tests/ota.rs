//! en: `ota` against a board made of one UDP socket: what is refused before anything is sent, the
//! exit codes, and the discovery's port. The transfers themselves are tested in ch32rv-boot.
//! ja: 1 つの UDP の口で作ったボードに対する `ota`(送る前に断るもの、exit code、discovery の port)。
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::net::{SocketAddr, UdpSocket};
use std::process::{Command, Stdio};

/// Answers HELLO as a CH32V407WEU6 with 2000 bytes free and a password; nothing else.
fn board() -> SocketAddr {
    let s = UdpSocket::bind("127.0.0.1:0").unwrap();
    let addr = s.local_addr().unwrap();
    std::thread::spawn(move || {
        let mut b = [0u8; 2048];
        while let Ok((_, from)) = s.recv_from(&mut b) {
            assert_eq!(b[4], 0, "only HELLO may reach the board");
            let mut r = b"CHO1\x80".to_vec();
            r.extend([b[5], 0]);
            r.extend(2000u32.to_le_bytes());
            r.push(1);
            r.extend(b"bench\0CH32V407/CH32V407WEU6\0");
            let _ = s.send_to(&r, from);
        }
    });
    addr
}

fn image(name: &str, len: usize) -> String {
    let p = std::env::temp_dir().join(format!("ch32rv-ota-{}-{name}.bin", std::process::id()));
    std::fs::write(&p, vec![0x13; len]).unwrap();
    p.to_string_lossy().into_owned()
}

fn run(args: &[&str]) -> (i32, serde_json::Value) {
    let out = Command::new(env!("CARGO_BIN_EXE_ch32rv"))
        .args(args)
        .arg("--json")
        .env_remove("CH32RV_OTA_PASSWORD")
        .output()
        .unwrap();
    let v = common::envelope(&out.stdout);
    common::assert_envelope(&v);
    (out.status.code().unwrap(), v)
}

#[test]
fn refused_before_anything_is_sent() {
    let at = format!("ch32rv-ota://{}", board());
    let (small, big) = (image("small", 1000), image("big", 2001));
    let flash = |img: &str, more: &[&str]| {
        let mut a = vec!["ota", "flash", img, "--device", &at];
        a.extend(more);
        run(&a)
    };
    for (img, more, code, kind) in [
        (&small, &[][..], 15, "auth-failed"),
        // An IDE's empty password field is no password.
        (&small, &["--password", ""][..], 15, "auth-failed"),
        (
            &small,
            &["--password", "x", "--chip", "CH32V307VCT6"][..],
            23,
            "target-ambiguous",
        ),
        (&big, &["--password", "x"][..], 24, "capability-unsupported"),
        (&small, &["--host-port", "9"][..], 2, "usage"),
        (&small, &["--probe", "serial:X"][..], 2, "usage"),
    ] {
        let (c, v) = flash(img, more);
        assert_eq!(c, code, "{more:?}: {v}");
        assert_eq!(v["error"]["kind"], kind, "{more:?}: {v}");
    }
    let (c, v) = run(&["ota", "flash", &small, "--device", "/dev/ttyACM0"]);
    assert_eq!(c, 2, "{v}");
    // The IDE's port as --probe goes the same way.
    let (c, v) = run(&["flash", &small, "--probe", &at]);
    assert_eq!((c, &v["cmd"]), (15, &"flash".into()), "{v}");
    let _ = (std::fs::remove_file(small), std::fs::remove_file(big));
}

/// The board is a CH32V407WEU6: an ELF built for another chip is refused before anything is sent.
#[test]
fn an_elf_for_another_chip_is_refused() {
    let at = format!("ch32rv-ota://{}", board());
    let warned = |v: &serde_json::Value, code: &str| {
        v["warnings"]
            .as_array()
            .is_some_and(|w| w.iter().any(|w| w["code"] == code))
    };
    // Past the check, the board asks for its password (15).
    for (n, chip, more, code) in [
        ("a", "CH32V203/CH32V203RBT6", &[][..], 23),
        ("b", "CH32V203/ANY", &[][..], 23),
        ("c", "CH32V407/CH32V407WEU6", &[][..], 15),
        ("d", "CH32V407/ANY", &[][..], 15),
        // A part the DB does not have goes by its series.
        ("e", "CH32V203/CH32V203XXXX", &[][..], 23),
        // The image against --chip, though the board is that chip.
        (
            "f",
            "CH32V203/CH32V203RBT6",
            &["--chip", "CH32V407WEU6"][..],
            23,
        ),
        (
            "g",
            "CH32V407/CH32V407WEU6",
            &["--chip", "CH32V407"][..],
            15,
        ),
    ] {
        let img = common::elf_for(n, chip);
        let mut a = vec!["ota", "flash", &img, "--device", &at];
        a.extend(more);
        let (c, v) = run(&a);
        assert_eq!(c, code, "{chip} {more:?}: {v}");
        if code == 23 {
            let m = v["error"]["msg"].as_str().unwrap();
            assert!(m.contains("the image is built for CH32V203"), "{v}");
        }
        assert!(!warned(&v, "image-chip-unknown"), "{v}");
        let _ = std::fs::remove_file(img);
    }
    // A .bin says nothing: told, unless --chip vouches for it.
    let bin = image("mute", 1000);
    let (_, v) = run(&["ota", "flash", &bin, "--device", &at]);
    assert!(warned(&v, "image-chip-unknown"), "{v}");
    let (_, v) = run(&[
        "ota",
        "flash",
        &bin,
        "--device",
        &at,
        "--chip",
        "CH32V407WEU6",
    ]);
    assert!(!warned(&v, "image-chip-unknown"), "{v}");
    // So does an ELF for a chip the DB does not have.
    let odd = common::elf_for("odd", "CH32Z999/ANY");
    let (_, v) = run(&["ota", "flash", &odd, "--device", &at]);
    assert!(warned(&v, "image-chip-unknown"), "{v}");
    // Every command that writes an image compares it with --chip before it opens a device.
    let img = common::elf_for("all", "CH32V203/ANY");
    for cmd in [
        &["flash"][..],
        &["run"],
        &["isp", "flash"],
        &["boot", "hid", "flash"],
        &["boot", "dfu", "flash"],
        &["boot", "iap", "flash"],
        &["ota", "flash", "--device", "espota://127.0.0.1:9"],
    ] {
        let mut a = cmd.to_vec();
        a.extend([img.as_str(), "--chip", "CH32V407"]);
        let (c, v) = run(&a);
        assert_eq!(c, 23, "{cmd:?}: {v}");
    }
    for f in [bin, odd, img] {
        let _ = std::fs::remove_file(f);
    }
}

/// The same for a .bin, by the mark at 0x18, and `--allow-other-chip` past it.
#[test]
fn a_bin_for_another_chip_is_refused_unless_allowed() {
    let at = format!("ch32rv-ota://{}", board());
    let unknown = |v: &serde_json::Value| {
        v["warnings"]
            .as_array()
            .is_some_and(|w| w.iter().any(|w| w["code"] == "image-chip-unknown"))
    };
    let allow = "--allow-other-chip";
    // Past the check, the board asks for its password (15). `told`: the warning that nothing says
    // what the image is for.
    for (n, mark, more, code, told) in [
        ("part", b"V203RBT6", &[][..], 23, false),
        ("any", b"V203\0\0\0\0", &[][..], 23, false),
        ("chip", b"V203RBT6", &["--chip", "CH32V407"][..], 23, false),
        ("same", b"V407WEU6", &[][..], 15, false),
        ("same-any", b"V407\0\0\0\0", &[][..], 15, false),
        ("allowed", b"V203RBT6", &[allow][..], 15, false),
        (
            "allowed-chip",
            b"V203RBT6",
            &[allow, "--chip", "CH32V407"][..],
            15,
            false,
        ),
        // --chip itself is still held to the board.
        (
            "wrong-chip",
            b"V203RBT6",
            &[allow, "--chip", "CH32V203"][..],
            23,
            false,
        ),
        // Another tool's image: written, and told.
        ("zeros", &[0; 8], &[][..], 15, true),
        ("no-series", b"Z999\0\0\0\0", &[][..], 15, true),
        (
            "no-series-chip",
            b"Z999ABCD",
            &["--chip", "CH32V407"][..],
            15,
            false,
        ),
    ] {
        let img = common::bin_for(n, mark);
        let mut a = vec!["ota", "flash", &img, "--device", &at];
        a.extend(more);
        let (c, v) = run(&a);
        assert_eq!((c, unknown(&v)), (code, told), "{n}: {v}");
        let _ = std::fs::remove_file(img);
    }
    let img = common::elf_for("allowed", "CH32V203/ANY");
    let (c, v) = run(&["ota", "flash", &img, "--device", &at, allow]);
    assert_eq!(c, 15, "{v}");
    let _ = std::fs::remove_file(img);
    // The mark is read on every command that writes an image.
    let img = common::bin_for("all", b"V203\0\0\0\0");
    for cmd in [
        &["flash"][..],
        &["isp", "flash"],
        &["boot", "hid", "flash"],
        &["boot", "dfu", "flash"],
        &["boot", "iap", "flash", "--slot", "0"],
        &["recover", "--method", "nrst", "--yes", "--image"],
    ] {
        let mut a = cmd.to_vec();
        a.extend([img.as_str(), "--chip", "CH32V407"]);
        let (c, v) = run(&a);
        assert_eq!(c, 23, "{cmd:?}: {v}");
    }
    let _ = std::fs::remove_file(img);
}

/// The IDE may open the monitor on the port it uploads through: told there is nothing to show.
#[test]
fn the_monitor_says_an_upload_port_has_no_console() {
    use std::io::Write as _;
    for (protocol, address, says) in [
        (
            "ch32rv-ota",
            "ch32rv-ota://192.0.2.1",
            "network upload port",
        ),
        ("ch32rv-iap", "ch32rv-iap://999-9", "no serial (CDC) port"),
    ] {
        let mut child = Command::new(env!("CARGO_BIN_EXE_ch32rv"))
            .args(["arduino", "monitor", "--protocol", protocol])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        // The monitor connects back here first, and stdin stays open until OPEN is answered.
        let ide = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let client = ide.local_addr().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        write!(stdin, "HELLO 1 \"t\"\nDESCRIBE\nOPEN {client} {address}\n").unwrap();
        let mut said: Vec<serde_json::Value> = Vec::new();
        for v in serde_json::Deserializer::from_reader(child.stdout.take().unwrap()).into_iter() {
            said.push(v.unwrap());
            if said.last().unwrap()["eventType"] == "open" {
                break;
            }
        }
        drop(stdin);
        let _ = child.wait();
        let of = |e: &str| said.iter().find(|v| v["eventType"] == e).unwrap();
        assert_eq!(of("describe")["port_description"]["protocol"], protocol);
        let open = of("open");
        assert_eq!(open["error"], true, "{open}");
        assert!(open["message"].as_str().unwrap().contains(says), "{open}");
    }
}

#[test]
fn listed_for_the_command_and_the_ide() {
    let addr = board();
    let cli = || {
        let mut c = Command::new(env!("CARGO_BIN_EXE_ch32rv"));
        c.env("CH32RV_OTA_TARGET", addr.to_string());
        c
    };
    let out = cli()
        .args(["ota", "list", "--wait", "300", "--json"])
        .output()
        .unwrap();
    let v = common::envelope(&out.stdout);
    common::assert_envelope(&v);
    let b = &v["result"]["boards"][0];
    assert_eq!(b["address"], format!("ch32rv-ota://{addr}"), "{v}");
    assert_eq!(b["sku"], "CH32V407WEU6");
    assert_eq!(
        (&b["password"], &b["capacity"]),
        (&true.into(), &2000.into())
    );

    let mut child = cli()
        .args(["arduino", "discovery"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    use std::io::{BufRead as _, Write as _};
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"HELLO 1 \"t\"\nSTART_SYNC\n").unwrap();
    let port = std::io::BufReader::new(child.stdout.take().unwrap())
        .lines()
        .map_while(Result::ok)
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(&l).ok())
        .find(|v| v["port"]["protocol"] == "ch32rv-ota")
        .expect("the board's port");
    assert_eq!(port["eventType"], "add");
    assert_eq!(port["port"]["address"], format!("ch32rv-ota://{addr}"));
    assert_eq!(port["port"]["properties"]["auth"], "yes");
    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();
}
