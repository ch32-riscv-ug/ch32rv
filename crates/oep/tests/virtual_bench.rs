//! Link/session integration against oep-client-python's virtual probe over TCP/PTY.
//! Python runs only for tests, in the consumer's own locked workspace. Missing setup fails.
//! ja: 自前のuv.lockで固定した仮想プローブを使用。準備失敗をskipしない。
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "virtual_bench/uv.rs"]
mod uv;
use std::io::{BufRead, BufReader};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Child, Stdio};
use std::time::Duration;

use ch32rv_oep::link::{Framing, Link};
use ch32rv_oep::registry;
use ch32rv_oep::session::{OepError, Probe, random_session_id};

struct Fake {
    child: Child,
    /// `PORT n` (TCP) or `PTY /dev/pts/N`.
    at: String,
}

impl Drop for Fake {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Start the required virtual probe, with the Rust loader hook.
fn fake_env(args: &[&str], env: &[(&str, &str)]) -> Option<Fake> {
    let dir = uv::client_dir()?;
    let hook =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/virtual_bench/loader_hook.py:loader");
    let mut cmd = uv::uv_run(&dir);
    cmd.args(["python", "-m", "oep_client.virtual_bench_serve"])
        .args(args)
        .arg("--run-hook")
        .arg(&hook)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd
        .spawn()
        .expect("failed to launch the required virtual probe");
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert!(
        line.starts_with("PORT ") || line.starts_with("PTY "),
        "virtual_bench_serve said {line:?}"
    );
    Some(Fake {
        child,
        at: line.trim().to_owned(),
    })
}

/// A TCP fake with `framing` (cobs / length) and extra `args`.
fn fake(framing: &str, args: &[&str]) -> Option<Fake> {
    let mut a = vec!["--tcp", "0", "--once", "--framing", framing];
    a.extend_from_slice(args);
    fake_env(&a, &[])
}

fn probe(f: &Fake, framing: Framing, timeout: Duration) -> Probe {
    let port: u16 = f.at.strip_prefix("PORT ").unwrap().parse().unwrap();
    let s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_nodelay(true).unwrap();
    let mut link = Link::new(Box::new(s), framing);
    link.set_timeout(timeout);
    Probe::connect(link).unwrap()
}

#[test]
fn discovery_and_session_over_cobs_with_console_noise() {
    let Some(f) = fake("cobs", &["--noise", "uptime 3 s\r\n"]) else {
        return;
    };
    let mut p = probe(&f, Framing::Cobs, Duration::from_secs(2));
    let l = p.limits();
    assert_eq!(l.revision, 1);
    assert_eq!(l.max_frame, 1024);

    let all = p.list("").unwrap();
    // fn 0 is the core: never listed (core §7.2).
    assert!(all.iter().all(|i| i.func != 0));
    // clock (core §7.7): lock- and session-free, the probe's own time in this boot.
    let c = p
        .link()
        .call(ch32rv_oep::link::Call {
            func: registry::core::FN,
            op: registry::core::op::CLOCK,
            session: None,
            payload: Vec::new(),
        })
        .unwrap();
    assert!(c.succeeded());
    assert_eq!(
        u32::from_le_bytes(c.payload[..4].try_into().unwrap()),
        p.limits().boot_id
    );
    assert!(all.iter().any(|i| i.name == "oep.target.riscv-dm"));
    assert!(all.iter().any(|i| i.name == "oep.wire.rvswd"));
    // list matches on label boundaries (core §7.2): `oep` finds every standard interface, `oep.`
    // (a trailing dot) finds nothing, `oep.wire` finds the wires only.
    let std = p.list("oep").unwrap();
    assert!(
        std.iter()
            .all(|i| i.name == "oep" || i.name.starts_with("oep."))
    );
    assert!(std.iter().any(|i| i.name == "oep.target.riscv-dm"));
    assert!(p.list("oep.").unwrap().is_empty());
    let wires = p.list("oep.wire").unwrap();
    assert!(!wires.is_empty() && wires.iter().all(|i| i.name.starts_with("oep.wire.")));
    let dm = p.interface("oep.target.riscv-dm").unwrap();
    assert_ne!(dm.func, 0);

    let core = p.describe(registry::core::FN).unwrap();
    assert!(
        core.iter()
            .any(|t| t.tag == registry::core::tlvs::describe::UNIT_ID)
    );

    let sid = random_session_id();
    let o = p.open(sid, 3000, false, Some("ch32rv test")).unwrap();
    assert_eq!(o.boot_id, p.limits().boot_id);
    assert!(p.lock_state().unwrap().locked);
    p.keepalive().unwrap();
    p.end().unwrap();
    assert!(!p.lock_state().unwrap().locked);
    // No resume (core §6.4): the ended session's id is no_session, a new open is a new session.
    let r = p
        .link()
        .call(ch32rv_oep::link::Call {
            func: registry::core::FN,
            op: registry::core::op::KEEPALIVE,
            session: Some(sid),
            payload: Vec::new(),
        })
        .unwrap();
    assert_eq!(
        r.resolution,
        ch32rv_oep::codec::Resolution::Rejected(registry::reject_reasons::NO_SESSION)
    );
    p.open(random_session_id(), 3000, false, Some("ch32rv test"))
        .unwrap();
    p.end().unwrap();
    // Noise and the leading 0x00 of every answer were filtered, never mistaken for answers.
    assert_eq!(p.link().resyncs, 0);
}

#[test]
fn a_lost_answer_is_resent_once_with_the_same_corr_on_length_framing() {
    // The 2nd request (the first after confirm) goes unanswered once.
    let Some(f) = fake("length", &["--drop", "2"]) else {
        return;
    };
    let mut p = probe(&f, Framing::Length, Duration::from_millis(500));
    let all = p.list("").unwrap();
    assert!(!all.is_empty());
    assert_eq!(p.link().resyncs, 1);
}

#[test]
fn a_lost_answer_is_resent_on_cobs_without_resync() {
    let Some(f) = fake("cobs", &["--drop", "2"]) else {
        return;
    };
    let mut p = probe(&f, Framing::Cobs, Duration::from_millis(500));
    assert!(!p.list("").unwrap().is_empty());
    assert_eq!(p.link().resyncs, 0);
}

#[test]
fn another_session_is_locked_out_until_it_forces() {
    let Some(f) = fake("cobs", &[]) else {
        return;
    };
    let mut p = probe(&f, Framing::Cobs, Duration::from_secs(2));
    p.open(0x1111_1111, 5000, false, Some("ch32rv test"))
        .unwrap();
    match p.open(0x2222_2222, 5000, false, Some("ch32rv test")) {
        Err(OepError::Locked { remaining_ms, .. }) => {
            assert!(remaining_ms > 0 && remaining_ms <= 5000)
        }
        other => panic!("expected Locked, got {other:?}"),
    }
    p.open(0x2222_2222, 5000, true, None).unwrap();
    p.end().unwrap();
}

#[test]
fn pipelined_requests_answer_in_order() {
    let Some(f) = fake("length", &[]) else {
        return;
    };
    let mut p = probe(&f, Framing::Length, Duration::from_secs(2));
    p.open(random_session_id(), 3000, false, Some("ch32rv test"))
        .unwrap();
    // More than max_inflight (4) requests: the link must hold back and keep the order.
    let calls = (0..10)
        .map(|i| {
            let mut pl = registry::core::FN.to_le_bytes().to_vec();
            pl.extend_from_slice(&(i as u16 % 3).to_le_bytes());
            (registry::core::FN, registry::core::op::DESCRIBE, pl)
        })
        .collect();
    let r = p.exchange(calls).unwrap();
    assert_eq!(r.len(), 10);
    assert!(r.iter().all(|x| x.succeeded()));
    assert_eq!(r[0].payload, r[3].payload);
    assert_ne!(r[0].payload, r[1].payload);
    p.end().unwrap();
}

// ---- wire + riscv-dm ----

use ch32rv_dmi::{DebugModule, RegName, ResetMode, TargetAccess, resume_ch32};
use ch32rv_oep::target::{AttachOptions, OepDtm, WireKind, attach, detach};

#[test]
fn attach_reports_the_wch_chip_id_and_blocks_round_trip() {
    let Some(f) = fake("cobs", &["--target-id", "0x20310500"]) else {
        return;
    };
    let mut p = probe(&f, Framing::Cobs, Duration::from_secs(2));
    p.open(random_session_id(), 3000, false, Some("ch32rv test"))
        .unwrap();
    let a = attach(
        &mut p,
        WireKind::Rvswd,
        AttachOptions {
            halt: true,
            max_speed_hz: Some(1_000_000),
            pins: None,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(a.wch_chip_id, Some(0x2031_0500));
    assert!(a.speed_hz <= 1_000_000);
    assert!(!a.existing);
    // No idle_clock asked: the probe rests a V203 high and says so (oep-if-debug §3.1).
    use ch32rv_oep::registry::wire_rvswd::enums::idle_clock;
    assert_eq!(a.idle_clock, Some(idle_clock::HIGH));
    // Attaching again makes no second connection on held pins: unavailable, cause 1 pin_in_use
    // (oep-if-debug §1; sharing one is a broker's business, not the probe's).
    match attach(&mut p, WireKind::Rvswd, AttachOptions::default()) {
        Err(ch32rv_oep::session::OepError::Rejected { reason, payload }) => {
            assert_eq!(reason, ch32rv_oep::registry::reject_reasons::UNAVAILABLE);
            let cause = ch32rv_oep::codec::parse_tlvs(&payload)
                .unwrap()
                .into_iter()
                .find(|t| t.tag == ch32rv_oep::registry::core::tlvs::unavailable_payload::CAUSE)
                .map(|t| t.value);
            assert_eq!(
                cause,
                Some(vec![
                    ch32rv_oep::registry::core::enums::unavailable_cause::PIN_IN_USE
                ])
            );
        }
        other => panic!("a second attach on held pins: {other:?}"),
    }

    let mut t = OepDtm::new(&mut p, a.connection).unwrap();
    let max = t.max_block_words();
    assert!((1..=256).contains(&max));
    // More words than one block holds: split and pipelined, read back the same.
    let words: Vec<u32> = (0..(max as u32 * 2 + 7))
        .map(|i| i.wrapping_mul(0x9E37_79B9))
        .collect();
    t.write_words(0x2000_0000, &words).unwrap();
    assert_eq!(t.read_words(0x2000_0000, words.len()).unwrap(), words);

    // The Debug Module code runs on it unchanged: the pc through an abstract command.
    let pc = DebugModule::new(&mut t).read_reg(RegName::Pc).unwrap();
    assert_eq!(pc, 0x100);

    let r = t
        .run_until_halt(
            0x2000_0000,
            &[(ch32rv_dmi::access::regno::A0, 5)],
            &[ch32rv_dmi::access::regno::A0],
            Duration::from_millis(200),
        )
        .unwrap();
    // The loader hook plays ch32rv's loader: stop at +4 with a0 = 0.
    assert!(r.stopped);
    assert_eq!(r.dpc, 0x2000_0004);
    assert_eq!(r.outs, vec![0]);

    let rr = t.reset(ResetMode::HaltAtReset).unwrap();
    assert_eq!(rr.pc, 0);
    detach(&mut p, WireKind::Rvswd, a.connection).unwrap();
    p.end().unwrap();
}

#[test]
fn a_ch32l103_rests_low_by_its_target_id_in_attach_and_connections() {
    use ch32rv_oep::registry::wire_rvswd::enums::idle_clock;
    let Some(f) = fake("cobs", &["--target-id", "0x10310710"]) else {
        return;
    };
    let mut p = probe(&f, Framing::Cobs, Duration::from_secs(2));
    p.open(random_session_id(), 3000, false, Some("ch32rv test"))
        .unwrap();
    let a = attach(&mut p, WireKind::Rvswd, AttachOptions::default()).unwrap();
    assert_eq!(a.idle_clock, Some(idle_clock::LOW));
    let func = p.interface(WireKind::Rvswd.interface()).unwrap().func;
    let c = ch32rv_oep::target::connections(&mut p, func).unwrap();
    assert_eq!(c.len(), 1);
    assert_eq!(c[0].connection, a.connection);
    assert_eq!(c[0].idle_clock, Some(idle_clock::LOW));
    detach(&mut p, WireKind::Rvswd, a.connection).unwrap();
    // Closed, not lost: the port stays driven at its rest (oep-if-debug §2.2, the hold), so an
    // L103 keeps its halt until the next host attaches.
    let held = ch32rv_oep::target::holds(&mut p, func).unwrap();
    assert_eq!(held.len(), 1);
    assert_eq!((held[0].swdio, held[0].swclk), (c[0].swdio, c[0].swclk));
    assert_eq!(held[0].rest, idle_clock::LOW);
    assert!(
        ch32rv_oep::target::connections(&mut p, func)
            .unwrap()
            .is_empty()
    );
    p.end().unwrap();
}

#[test]
fn a_resume_that_does_not_take_is_issued_again() {
    // Two misses, like a CH32V006 now and then (set up by the loader hook's first run): the CH32
    // rule re-issues while dpc is unmoved.
    let Some(f) = fake_env(
        &["--tcp", "0", "--once", "--framing", "cobs"],
        &[("CH32RV_FAKE_RESUME_MISSES", "2")],
    ) else {
        return;
    };
    let mut p = probe(&f, Framing::Cobs, Duration::from_secs(2));
    p.open(random_session_id(), 3000, false, Some("ch32rv test"))
        .unwrap();
    let a = attach(
        &mut p,
        WireKind::Rvswd,
        AttachOptions {
            halt: true,
            ..AttachOptions::default()
        },
    )
    .unwrap();
    let mut t = OepDtm::new(&mut p, a.connection).unwrap();
    t.run_until_halt(0x2000_0000, &[], &[], Duration::from_millis(100))
        .unwrap();
    let ran = resume_ch32(&mut t, |t| DebugModule::new(t).read_reg(RegName::Pc)).unwrap();
    assert!(ran);
}

// ---- flash through the RAM loader ----

fn flash_through(
    env: &[(&str, &str)],
) -> Option<(ch32rv_flash::loader::LoaderReport, Vec<u32>, Vec<u8>)> {
    let f = fake_env(&["--tcp", "0", "--once", "--framing", "cobs"], env)?;
    let mut p = probe(&f, Framing::Cobs, Duration::from_secs(2));
    p.open(random_session_id(), 3000, false, Some("ch32rv test"))
        .unwrap();
    let a = attach(
        &mut p,
        WireKind::Rvswd,
        AttachOptions {
            halt: true,
            ..AttachOptions::default()
        },
    )
    .unwrap();
    let mut t = OepDtm::new(&mut p, a.connection).unwrap();
    // 700 bytes from mid-page (100..800): four 256-byte pages, the bytes around the image preserved.
    let base = 0x0800_0000u32;
    let image: Vec<u8> = (0..700u32).map(|i| (i * 7 + 3) as u8).collect();
    let seg = ch32rv_flash::Segment {
        addr: base + 100,
        data: image.clone(),
    };
    let plan = ch32rv_flash::loader::plan_for_family("CH32X035").unwrap();
    let mut seen = 0;
    let report = ch32rv_flash::loader::program(&mut t, plan, &[seg], &mut |d, _| seen = d).unwrap();
    assert_eq!(seen, 4);
    let back = t.read_words(base, 256 * 4 / 4).unwrap();
    Some((report, back, image))
}

fn check_image(back: &[u32], image: &[u8]) {
    let bytes: Vec<u8> = back.iter().flat_map(|w| w.to_le_bytes()).collect();
    assert_eq!(&bytes[100..800], image);
    // Outside the image: what the (blank, zero) fake held before.
    assert!(bytes[..100].iter().all(|&b| b == 0));
    assert!(bytes[800..].iter().all(|&b| b == 0));
}

#[test]
fn flash_through_the_loader() {
    let Some((r, back, image)) = flash_through(&[]) else {
        return;
    };
    assert_eq!(r.pages, 4);
    assert_eq!(r.rewritten, 0);
    check_image(&back, &image);
}

#[test]
fn flash_reissues_a_run_that_did_not_start_and_rewrites_a_bad_page() {
    // Runs 1-2 do not start; run 3 (the one run that writes all four pages) writes the first
    // page wrong once, so that page alone is written again.
    let Some((r, back, image)) =
        flash_through(&[("CH32RV_FAKE_NOSTART", "2"), ("CH32RV_FAKE_GARBLE", "3")])
    else {
        return;
    };
    assert_eq!(r.restarted_runs, 2);
    assert_eq!(r.rewritten, 1);
    check_image(&back, &image);
}

// ---- the serial path, on the fake's pty ----

#[test]
#[cfg_attr(
    windows,
    ignore = "the virtual probe's serial port is a pty (Unix only)"
)]
fn a_pty_is_opened_exclusively_and_speaks_cobs() {
    let Some(f) = fake_env(&["--pty", "--noise", "boot text\r\n"], &[]) else {
        return;
    };
    let path = f.at.strip_prefix("PTY ").unwrap().to_owned();
    let mut p = Probe::connect(ch32rv_oep::link::open_serial(&path).unwrap()).unwrap();
    assert_eq!(p.limits().revision, 1);
    assert!(!p.list("oep").unwrap().is_empty());
    // The first open made the tty exclusive: a second host cannot open it.
    assert!(ch32rv_oep::link::open_serial(&path).is_err());
    p.open(random_session_id(), 3000, false, Some("ch32rv test"))
        .unwrap();
    p.end().unwrap();
}

// ---- position streams ----

use ch32rv_oep::stream::{Mechanism, PosStream};

#[test]
fn the_console_streams_what_the_target_prints() {
    let Some(f) = fake("cobs", &["--console", "uptime %d\r\n", "--every", "50"]) else {
        return;
    };
    let mut p = probe(&f, Framing::Cobs, Duration::from_secs(2));
    p.open(random_session_id(), 3000, false, Some("ch32rv test"))
        .unwrap();
    // Do not stop a running target to watch it.
    let a = attach(&mut p, WireKind::Rvswd, AttachOptions::default()).unwrap();
    let mut s = PosStream::open_console(&mut p, a.connection, Mechanism::Dmseq).unwrap();
    s.start_at_last_reset(&mut p).unwrap();
    let mut got = Vec::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while !String::from_utf8_lossy(&got).contains("uptime") {
        assert!(std::time::Instant::now() < deadline, "no console output");
        got.extend(s.poll(&mut p, 512).unwrap().data);
        std::thread::sleep(Duration::from_millis(20));
    }
    // The host's input goes back; a dmseq write takes at most 2 bytes per request.
    let taken = s.write(&mut p, b"ok\n").unwrap();
    assert!((1..=3).contains(&taken), "{taken}");
    p.end().unwrap();
}

// ---- ports (labels) ----

#[test]
fn ports_and_lines_are_read_from_the_labels_without_the_lock() {
    let Some(f) = fake(
        "cobs",
        &[
            // Pins the host picks; a label written in capitals keeps them, and a plain pin name
            // names no port.
            "--profile",
            "rp2350-pins",
            "--label",
            "2=X035.swdio",
            "--label",
            "3=x035.swclk",
            "--label",
            "4=spare.swdio",
            "--label",
            "5=NRST",
            "--target-id",
            "0x035e0601",
        ],
    ) else {
        return;
    };
    let mut p = probe(&f, Framing::Cobs, Duration::from_secs(2));
    // No session opened: all of this is lock-free.
    let labels = ch32rv_oep::config::labels(&mut p).unwrap();
    let ports = ch32rv_oep::config::ports_named(&labels);
    assert_eq!(ports, ["X035", "spare"], "{labels:?}");
    let line = |port, name| ch32rv_oep::config::find_line(&labels, port, name);
    assert_eq!(line("x035", "swdio"), Some(2));
    assert_eq!(line("x035", "swclk"), Some(3));
    assert_eq!(line("spare", "swclk"), None);
}
