//! en: The per-probe broker (docs/oep-host.ja.md §7.2) on the spec side's fake probe (pty): two
//! clients at once, each with its own corr numbering; a connection both use survives one client's
//! detach and is detached on the probe only by its last user; the broker ends, and its endpoint
//! goes, once the last client has left. The locked virtual backend is required.
//! ja: ブローカーを偽の probe(pty)で試験する。2 つの client、共有の接続の detach、最後の client で終わる。
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;
#[path = "../../crates/oep/tests/virtual_bench/uv.rs"]
mod uv;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use ch32rv_dmi::TargetAccess;
use ch32rv_oep::link::open_tcp;
use ch32rv_oep::session::Probe;
use ch32rv_oep::target::{AttachOptions, OepDtm, WireKind, attach, detach};

struct Kill(Child);

impl Drop for Kill {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The fake on a pty: (process, pty path).
fn fake_pty() -> Option<(Kill, String)> {
    let dir = uv::client_dir()?;
    let mut child = uv::uv_run(&dir)
        .args(["python", "-m", "oep_client.virtual_bench_serve", "--pty"])
        .args(["--target-id", "0x20310500"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("failed to launch the required virtual probe");
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let pty = line.trim().strip_prefix("PTY ").unwrap().to_owned();
    Some((Kill(child), pty))
}

fn ch32rv(args: &[&str]) -> std::process::Output {
    uv::with_runtime(Command::new(env!("CARGO_BIN_EXE_ch32rv")))
        .args(args)
        .output()
        .unwrap()
}

/// `broker endpoint --json`'s endpoint, or None.
fn endpoint(pty: &str) -> Option<String> {
    let out = ch32rv(&["broker", "endpoint", "--probe", pty, "--json"]);
    let v: serde_json::Value = common::envelope(&out.stdout);
    v["result"]["endpoint"].as_str().map(str::to_owned)
}

/// A ch32rv tool's link to the broker: it shares the broker's lock (host guide §7).
fn client(ep: &str) -> Probe {
    let mut p = Probe::connect(open_tcp(ep).unwrap()).unwrap();
    p.set_share(true);
    p.open(
        ch32rv_oep::session::random_session_id(),
        3000,
        false,
        Some("test"),
    )
    .unwrap();
    p
}

fn halted(p: &mut Probe, conn: u32) -> Result<(), String> {
    let mut t = OepDtm::new(p, conn).map_err(|e| e.to_string())?;
    t.halt().map_err(|e| e.to_string())
}

#[test]
#[cfg_attr(
    windows,
    ignore = "the virtual probe's serial port is a pty (Unix only)"
)]
fn two_clients_share_one_broker_and_it_ends_with_the_last() {
    let Some((_fake, pty)) = fake_pty() else {
        return;
    };
    // Start the broker the way a client does, and wait for its endpoint.
    let _broker = Kill(
        uv::with_runtime(Command::new(env!("CARGO_BIN_EXE_ch32rv")))
            .args(["broker", "serve", "--probe", pty.as_str()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    let ep = loop {
        if let Some(ep) = endpoint(&pty) {
            break ep;
        }
        assert!(
            Instant::now() < deadline,
            "the broker published no endpoint"
        );
        std::thread::sleep(Duration::from_millis(50));
    };

    let mut a = client(&ep);
    let mut b = client(&ep);
    let opt = AttachOptions {
        halt: true,
        ..AttachOptions::default()
    };
    let ca = attach(&mut a, WireKind::Rvswd, opt).unwrap();
    let cb = attach(&mut b, WireKind::Rvswd, opt).unwrap();
    assert_eq!(ca.connection, cb.connection);
    let conn = ca.connection;

    // A lets go: B's use keeps the connection on the probe.
    detach(&mut a, WireKind::Rvswd, conn).unwrap();
    halted(&mut b, conn).unwrap();
    drop(a);

    // B, the last user, detaches: now the probe closes it.
    detach(&mut b, WireKind::Rvswd, conn).unwrap();
    let err = halted(&mut b, conn).unwrap_err();
    assert!(err.contains("0x0a") || err.contains("reason 0x0a"), "{err}");
    drop(b);

    // The last client left: after its linger (3 s, for an IDE's monitor-then-upload) the broker
    // ends and takes its endpoint with it. `broker endpoint` only connects, so it does not keep
    // the broker up.
    let deadline = Instant::now() + Duration::from_secs(6);
    while endpoint(&pty).is_some() {
        assert!(
            Instant::now() < deadline,
            "the broker outlived its last client"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A broker that was killed leaves its session on the probe. The next one ends it at once: the
/// lease (10 s) is longer than GDB waits for a server.
#[test]
#[cfg_attr(
    windows,
    ignore = "the virtual probe's serial port is a pty (Unix only)"
)]
fn a_killed_brokers_session_is_not_waited_for() {
    let Some((_fake, pty)) = fake_pty() else {
        return;
    };
    let serve = || {
        Kill(
            uv::with_runtime(Command::new(env!("CARGO_BIN_EXE_ch32rv")))
                .args(["broker", "serve", "--probe", pty.as_str()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        )
    };
    let up = |within: Duration| {
        let start = Instant::now();
        loop {
            if let Some(ep) = endpoint(&pty) {
                return ep;
            }
            assert!(start.elapsed() < within, "no broker after {within:?}");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    // Enough requests that the next broker's first one looks older than the last.
    let first = serve();
    let mut a = client(&up(Duration::from_secs(10)));
    let conn = attach(&mut a, WireKind::Rvswd, AttachOptions::default())
        .unwrap()
        .connection;
    halted(&mut a, conn).unwrap();
    drop(first); // killed: no end reaches the probe
    let _second = serve();
    up(Duration::from_secs(5));
}

#[test]
#[cfg_attr(
    windows,
    ignore = "the virtual probe's serial port is a pty (Unix only)"
)]
fn the_broker_opens_a_new_session_after_the_probe_restarts() {
    // oep-client-python's virtual_bench_serve restarts on a `reboot` line on its stdin (new boot_id, every
    // session forgotten). The broker's next upstream request gets no_session: it passes that on,
    // opens a new session, and the client's next attach goes through (CHANGELOG, 2026-10-06).
    let Some(dir) = uv::client_dir() else {
        return;
    };
    let mut child = uv::uv_run(&dir)
        .args(["python", "-m", "oep_client.virtual_bench_serve", "--pty"])
        .args(["--target-id", "0x20310500"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut fake_in = child.stdin.take().unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let pty = line.trim().strip_prefix("PTY ").unwrap().to_owned();
    let (said, heard) = std::sync::mpsc::channel::<String>();
    let err = child.stderr.take().unwrap();
    std::thread::spawn(move || {
        for l in BufReader::new(err).lines().map_while(Result::ok) {
            let _ = said.send(l);
        }
    });
    let _fake = Kill(child);
    let _broker = Kill(
        uv::with_runtime(Command::new(env!("CARGO_BIN_EXE_ch32rv")))
            .args(["broker", "serve", "--probe", pty.as_str()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    let ep = loop {
        if let Some(ep) = endpoint(&pty) {
            break ep;
        }
        assert!(
            Instant::now() < deadline,
            "the broker published no endpoint"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    let mut a = client(&ep);
    let opt = AttachOptions {
        halt: true,
        ..AttachOptions::default()
    };
    let conn = attach(&mut a, WireKind::Rvswd, opt).unwrap().connection;
    halted(&mut a, conn).unwrap();

    // The probe restarts under the broker.
    use std::io::Write;
    writeln!(fake_in, "reboot").unwrap();
    fake_in.flush().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let l = heard
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("virtual_bench_serve did not say it rebooted");
        if l.contains("rebooted") {
            break;
        }
    }

    // The old connection is gone with the restart, and so is the client's session (core §9:
    // the request meets no_session, from the probe or the broker) ...
    assert!(halted(&mut a, conn).is_err());
    // ... and the broker is still there, with a new session: the client opens again and a fresh
    // attach works.
    let deadline = Instant::now() + Duration::from_secs(5);
    let again = loop {
        let opened = a.open(
            ch32rv_oep::session::random_session_id(),
            3000,
            false,
            Some("test"),
        );
        match opened.and_then(|_| attach(&mut a, WireKind::Rvswd, opt)) {
            Ok(at) => break at,
            Err(e) => {
                assert!(
                    Instant::now() < deadline,
                    "no attach after the restart: {e}"
                );
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    };
    halted(&mut a, again.connection).unwrap();
}

#[test]
#[cfg_attr(
    windows,
    ignore = "the virtual probe's serial port is a pty (Unix only)"
)]
fn a_client_restarts_the_probe_through_the_broker() {
    // oep.probe.restart's restart from a client (host guide §5.2): the broker forwards it under
    // its own session, passes the success answer on, then closes its transport to the probe and
    // ends (transports §1). The client waits for the probe and starts over: a new broker finds
    // the probe with a new boot_id, and attach works there.
    let Some((_fake, pty)) = fake_pty() else {
        return;
    };
    let start = || {
        Kill(
            uv::with_runtime(Command::new(env!("CARGO_BIN_EXE_ch32rv")))
                .args(["broker", "serve", "--probe", pty.as_str()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        )
    };
    let wait_endpoint = || {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(ep) = endpoint(&pty) {
                break ep;
            }
            assert!(
                Instant::now() < deadline,
                "the broker published no endpoint"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let mut first = start();
    let mut a = client(&wait_endpoint());
    let opt = AttachOptions {
        halt: true,
        ..AttachOptions::default()
    };
    attach(&mut a, WireKind::Rvswd, opt).unwrap();
    let before = a.limits().boot_id;
    let wait = a
        .restart_max_ms()
        .unwrap()
        .expect("the fake offers oep.probe.restart");
    a.request_restart().unwrap();
    // The broker ends on its own after passing the answer on.
    let deadline = Instant::now() + Duration::from_secs(5);
    while first.0.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "the broker did not end");
        std::thread::sleep(Duration::from_millis(50));
    }
    drop(a);
    std::thread::sleep(Duration::from_millis(u64::from(wait)));
    let _second = start();
    let mut b = client(&wait_endpoint());
    assert_ne!(b.limits().boot_id, before, "the boot_id did not change");
    let again = attach(&mut b, WireKind::Rvswd, opt).unwrap();
    halted(&mut b, again.connection).unwrap();
}

#[test]
fn a_probe_announced_by_dns_sd_is_found_and_used_by_its_unit_id() {
    // virtual_bench_serve --tcp --announce answers `_oep._tcp` DNS-SD on this host (oep-spec
    // transports §3). `probe list` lists it under `network` as `oep://<unit_id>`, and that address
    // finds it (no `via`, `via=net`, `via=tcp:`), opens it over TCP and checks describe's unit_id.
    let Some(dir) = uv::client_dir() else {
        return;
    };
    let unit = format!("{:012x}", u64::from(std::process::id()) << 8 | 0xab);
    let mut child = uv::uv_run(&dir)
        .args([
            "python",
            "-m",
            "oep_client.virtual_bench_serve",
            "--tcp",
            "0",
        ])
        .args(["--announce", "--profile", "esp32-v003", "--unit-id", &unit])
        .args(["--target-id", "0x00300500"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let _bench = Kill(child);
    let port = line.trim().strip_prefix("PORT ").unwrap().to_owned();

    let out = ch32rv(&["probe", "list", "--json"]);
    let v: serde_json::Value = common::envelope(&out.stdout);
    let net = v["result"]["network"].as_array().unwrap();
    let Some(found) = net.iter().find(|n| n["unit_id"] == unit.as_str()) else {
        // A host with no multicast route at all (a bare container): nothing to test here.
        eprintln!("skip: no DNS-SD answer on this host ({net:?})");
        return;
    };
    assert!(
        found["tcp"]
            .as_str()
            .unwrap()
            .ends_with(&format!(":{port}")),
        "{found}"
    );

    assert_eq!(found["address"], format!("oep://{unit}"), "{found}");
    // Every route to the one place meets one broker, keyed by the unit id (as a USB probe of that
    // unit id would be), whose endpoint `broker endpoint` names below.
    for probe in [
        format!("oep://{unit}/v003?via=tcp:127.0.0.1:{port}"),
        format!("oep://{unit}/v003?via=net"),
        format!("oep://{unit}/v003"),
    ] {
        let out = ch32rv(&["target", "info", "--probe", &probe, "--json"]);
        let v: serde_json::Value = common::envelope(&out.stdout);
        assert_eq!(v["ok"], true, "{probe}: {v}");
        assert_eq!(
            v["result"]["target"]["chip_id"], "0x00300500",
            "{probe}: {v}"
        );
    }
    // A probe on TCP is used through its broker like one on a serial port: the broker the
    // commands started is still lingering, and `broker endpoint` names it.
    let out = ch32rv(&[
        "broker",
        "endpoint",
        "--probe",
        &format!("oep://{unit}?via=net"),
        "--json",
    ]);
    let v: serde_json::Value = common::envelope(&out.stdout);
    let by_unit = v["result"]["endpoint"].as_str().map(str::to_owned);
    assert!(by_unit.is_some(), "{v}");
    // It publishes itself where any tool finds it (OEP host guide §7.2): `oep/brokers/<unit>.json`
    // in the user's runtime directory, 0600, beside its `<unit>.lock`.
    let brokers = uv::test_runtime_dir().join("oep").join("brokers");
    let file = brokers.join(format!("{unit}.json"));
    assert_eq!(v["result"]["file"], file.display().to_string(), "{v}");
    let rec: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(rec["unit_id"], unit.as_str(), "{rec}");
    assert_eq!(
        rec["endpoints"],
        serde_json::json!([{"kind": "tcp", "address": by_unit.clone().unwrap()}]),
        "{rec}"
    );
    assert_eq!(
        rec["share"],
        serde_json::json!(["oep.probe.share"]),
        "{rec}"
    );
    assert_eq!(rec["implementation"]["name"], "ch32rv", "{rec}");
    assert_eq!(
        rec["implementation"]["version"],
        env!("CARGO_PKG_VERSION"),
        "{rec}"
    );
    assert_eq!(rec["pid"], v["result"]["pid"], "{rec}");
    assert!(
        rec["started"]
            .as_str()
            .is_some_and(|t| t.len() == 20 && t.ends_with('Z')),
        "{rec}"
    );
    assert!(brokers.join(format!("{unit}.lock")).exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&file), 0o600);
        assert_eq!(mode(&brokers), 0o700);
    }
    // Named with another route it is the same broker (a lock key ignores `via`).
    let out = ch32rv(&[
        "broker",
        "endpoint",
        "--probe",
        &format!("oep://{unit}?via=tcp:127.0.0.1:{port}"),
        "--json",
    ]);
    let v: serde_json::Value = common::envelope(&out.stdout);
    assert_eq!(
        v["result"]["endpoint"].as_str().map(str::to_owned),
        by_unit,
        "{v}"
    );
}

#[test]
fn a_probe_another_host_holds_is_waited_for_lock_timeout_then_busy() {
    // Another host's session holds the probe (a long lease): the broker ch32rv starts waits
    // `--lock-timeout` for it and gives up, and the command exits 13 (device-busy, §3.7).
    let Some(dir) = uv::client_dir() else {
        return;
    };
    let unit = format!("{:012x}", u64::from(std::process::id()) << 8 | 0xcd);
    let mut child = uv::uv_run(&dir)
        .args([
            "python",
            "-m",
            "oep_client.virtual_bench_serve",
            "--tcp",
            "0",
        ])
        .args(["--unit-id", &unit, "--target-id", "0x20310500"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let _bench = Kill(child);
    let port = line.trim().strip_prefix("PORT ").unwrap().to_owned();
    let mut holder = Probe::connect(open_tcp(&format!("127.0.0.1:{port}")).unwrap()).unwrap();
    holder
        .open(
            ch32rv_oep::session::random_session_id(),
            30_000,
            false,
            Some("other host"),
        )
        .unwrap();

    let started = Instant::now();
    let out = ch32rv(&[
        "target",
        "info",
        "--probe",
        &format!("oep://{unit}?via=tcp:127.0.0.1:{port}"),
        "--lock-timeout",
        "1",
        "--json",
    ]);
    let v: serde_json::Value = common::envelope(&out.stdout);
    assert_eq!(out.status.code(), Some(13), "{v}");
    assert_eq!(v["error"]["kind"], "device-busy", "{v}");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    let _ = holder.end();
}

#[test]
#[cfg_attr(
    windows,
    ignore = "the virtual probe's serial port is a pty (Unix only)"
)]
fn a_broker_of_another_ch32rv_is_waited_for_then_refused_with_its_version_and_pid() {
    // A broker of another ch32rv holds the probe (here: ours, its broker record rewritten to
    // another version): a client waits `--lock-timeout` for it and exits 13 naming it; when it
    // ends meanwhile (its last client leaves), the client starts its own and goes on (§3.7).
    let Some((_fake, pty)) = fake_pty() else {
        return;
    };
    let mut broker = Kill(
        uv::with_runtime(Command::new(env!("CARGO_BIN_EXE_ch32rv")))
            .args(["broker", "serve", "--probe", pty.as_str()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let pid = broker.0.id();
    let deadline = Instant::now() + Duration::from_secs(5);
    let ep = loop {
        if let Some(ep) = endpoint(&pty) {
            break ep;
        }
        assert!(
            Instant::now() < deadline,
            "the broker published no endpoint"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    let out = ch32rv(&["broker", "endpoint", "--probe", pty.as_str(), "--json"]);
    let v: serde_json::Value = common::envelope(&out.stdout);
    assert_eq!(v["result"]["version"], env!("CARGO_PKG_VERSION"), "{v}");
    assert_eq!(v["result"]["pid"], pid, "{v}");
    // A client keeps it up.
    let holder = client(&ep);

    let file = std::fs::read_dir(uv::test_runtime_dir().join("ch32rv"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| {
            p.to_string_lossy().ends_with(".broker.json")
                && std::fs::read_to_string(p)
                    .ok()
                    .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
                    .is_some_and(|v| v["pid"] == pid)
        })
        .expect("the broker's endpoint file");
    let mut rec: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    rec["implementation"]["version"] = "0.0.0-other".into();
    std::fs::write(&file, rec.to_string()).unwrap();

    let started = Instant::now();
    let out = ch32rv(&[
        "target",
        "info",
        "--probe",
        pty.as_str(),
        "--lock-timeout",
        "1",
        "--json",
    ]);
    let v: serde_json::Value = common::envelope(&out.stdout);
    assert_eq!(out.status.code(), Some(13), "{v}");
    assert_eq!(v["error"]["kind"], "device-busy", "{v}");
    let msg = v["error"]["msg"].as_str().unwrap();
    assert!(
        msg.contains("ch32rv 0.0.0-other") && msg.contains(&format!("pid {pid}")),
        "{msg}"
    );
    let took = started.elapsed();
    assert!(
        took >= Duration::from_secs(1) && took < Duration::from_secs(5),
        "{took:?}"
    );

    // Its last client leaves while the next command waits: that broker ends (after its 3 s
    // linger), and the command starts its own broker and goes on.
    let cmd = std::thread::spawn({
        let pty = pty.clone();
        move || {
            ch32rv(&[
                "target",
                "info",
                "--probe",
                pty.as_str(),
                "--lock-timeout",
                "15",
                "--json",
            ])
        }
    });
    std::thread::sleep(Duration::from_millis(500));
    drop(holder);
    let out = cmd.join().unwrap();
    let v: serde_json::Value = common::envelope(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{v}");
    assert!(
        broker.0.try_wait().unwrap().is_some() || {
            std::thread::sleep(Duration::from_secs(1));
            broker.0.try_wait().unwrap().is_some()
        }
    );
}

/// `broker serve --probe <probe>` and its endpoint once published.
fn serve(probe: &str) -> (Kill, String) {
    let broker = Kill(
        uv::with_runtime(Command::new(env!("CARGO_BIN_EXE_ch32rv")))
            .args(["broker", "serve", "--probe", probe])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(ep) = endpoint(probe) {
            return (broker, ep);
        }
        assert!(
            Instant::now() < deadline,
            "the broker published no endpoint"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// en: The broker's lock as oep-spec host guide §7 has it, on the broker at `ep`: (1) clients
/// that open with the share extension hold the lock at once; (2) one without it meets core's
/// one lock (locked); (3) a forced open takes the lock from the sharers as from one holder; (4)
/// the confirm answer fits 64 bytes (core §7.1). Only sessions: nothing reaches the target.
/// ja: ブローカーのロック(host ガイド §7)の 4 点。session だけで、target には触れない。
fn shares_one_lock(ep: &str) {
    use ch32rv_oep::session::OepError;
    let sid = ch32rv_oep::session::random_session_id;
    fn locked<T>(r: Result<T, OepError>) -> bool {
        matches!(r, Err(OepError::Locked { .. }))
    }
    let plain = || Probe::connect(open_tcp(ep).unwrap()).unwrap();

    // (4) confirm: the answer's length, as the TCP framing carries it (length(u16) message).
    let mut s = std::net::TcpStream::connect(ep).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut confirm = b"OEP?".to_vec();
    confirm.extend_from_slice(&[1, 1]);
    let req = ch32rv_oep::codec::Request {
        corr: 1,
        func: ch32rv_oep::registry::core::FN,
        op: ch32rv_oep::registry::core::op::CONFIRM,
        session: None,
        payload: confirm,
    };
    std::io::Write::write_all(&mut s, &ch32rv_oep::codec::length_frame(&req.encode())).unwrap();
    let mut len = [0u8; 2];
    std::io::Read::read_exact(&mut s, &mut len).unwrap();
    let len = u16::from_le_bytes(len);
    assert!(
        len <= 64,
        "confirm answered {len} bytes, over core §7.1's 64"
    );
    drop(s);

    // (1) Two tools hold the lock at once; anyone sees it held.
    let mut a = client(ep);
    let mut b = client(ep);
    a.keepalive().unwrap();
    b.keepalive().unwrap();
    assert!(plain().lock_state().unwrap().locked);

    // (2) A client without the extension is locked out.
    let mut p = plain();
    assert!(locked(p.open(sid(), 3000, false, None)));

    // (3) A forced open takes it from both; they hear it on their next request.
    p.open(sid(), 3000, true, Some("plain")).unwrap();
    assert!(locked(a.keepalive()));
    assert!(locked(b.keepalive()));
    // While the plain client holds it, a tool's open is locked too.
    let mut c = Probe::connect(open_tcp(ep).unwrap()).unwrap();
    c.set_share(true);
    assert!(locked(c.open(sid(), 3000, false, None)));
    p.end().unwrap();
    assert!(matches!(a.keepalive(), Err(OepError::SessionEnded)));
    assert!(!plain().lock_state().unwrap().locked);
    // Free again: the tools share it once more.
    c.open(sid(), 3000, false, None).unwrap();
    c.end().unwrap();
    assert!(!plain().lock_state().unwrap().locked);
}

#[test]
#[cfg_attr(
    windows,
    ignore = "the virtual probe's serial port is a pty (Unix only)"
)]
fn the_broker_shares_one_lock_with_its_tools() {
    let Some((_fake, pty)) = fake_pty() else {
        return;
    };
    let (_broker, ep) = serve(&pty);
    shares_one_lock(&ep);
}

/// en: The same on a WCH-Link broker (the Link's own OEP face), on hardware: run with
/// `CH32RV_HW_WCHLINK=<Link serial>`; skipped without it. Sessions only, the target is not
/// touched. ja: 実機の WCH-Link のブローカーで同じことを確かめる(`CH32RV_HW_WCHLINK`)。
#[test]
fn a_wchlink_broker_shares_one_lock_with_its_tools() {
    let Ok(serial) = std::env::var("CH32RV_HW_WCHLINK") else {
        return;
    };
    // The bench's H417 Link shares its SWD pins with USB3 (bench note): never this one.
    assert_ne!(
        serial.to_ascii_uppercase(),
        "49808F06CE30",
        "not the H417's Link"
    );
    let (_broker, ep) = serve(&format!("wchlink://{serial}"));
    shares_one_lock(&ep);
}

/// en: The broker relays pushes (core §10.3 / §10.4): a client subscribes through it to the fake
/// probe's logic capture and streams, while it sends requests on the same session (the
/// ArduinoCore's capture-while-driving-the-console). oep-client-python's own stream does the
/// subscribe, the collecting and the unsubscribe; the broker passes the subscribe on and sends
/// the fn's data pushes to that client only. The stream runs at 10 kHz: what is checked is the
/// relay, and the fake probe (a Python process) drops a segment it could not send while it was
/// starved of the CPU - at 100 kHz on a loaded host (load 13-16 on 4 cores) 4-8 runs in 12 lost
/// one, the broker reading the link throughout; at 10 kHz none in 12, later one in 12 at load 17:
/// a capture that lost one is taken again, up to five times.
/// ja: ブローカーは通知を中継する。client がブローカー越しに偽の probe の logic の取り込みを購読し、
/// 同じ session で要求を送りながら stream する(oep-client-python の stream を使う)。速さは 10 kHz:
/// 確かめるのは中継で、偽の probe は CPU を待つ間に送れなかった segment を捨てる(負荷の高い host で
/// 100 kHz だと 12 回中 4〜8 回、10 kHz では 0 回、負荷 17 で 1 回)。捨てた回は 5 回まで取り直す。
#[test]
#[cfg_attr(
    windows,
    ignore = "the virtual probe's serial port is a pty (Unix only)"
)]
fn a_stream_capture_runs_through_the_broker_while_the_session_is_used() {
    let Some((_fake, pty)) = fake_pty() else {
        return;
    };
    let _broker = Kill(
        uv::with_runtime(Command::new(env!("CARGO_BIN_EXE_ch32rv")))
            .args(["broker", "serve", "--probe", pty.as_str()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    let ep = loop {
        if let Some(ep) = endpoint(&pty) {
            break ep;
        }
        assert!(
            Instant::now() < deadline,
            "the broker published no endpoint"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    // The client names the probe by its unit_id and checks it (host guide §5.3). This one stays
    // connected: a broker with no client ends after 3 s, and Python can take longer to start.
    let mut first = Probe::connect(open_tcp(&ep).unwrap()).unwrap();
    let unit = {
        let d = first.describe(0).unwrap();
        let t = d
            .iter()
            .find(|t| t.tag == ch32rv_oep::registry::core::tlvs::describe::UNIT_ID)
            .expect("describe's unit_id");
        String::from_utf8(t.value.clone()).unwrap()
    };
    let dir = uv::client_dir().expect("oep-client-python");
    let spool = std::env::temp_dir().join(format!("ch32rv-broker-stream-{}", std::process::id()));
    std::fs::create_dir_all(&spool).unwrap();
    let script = r#"
import sys
from oep_client import acquire, core, link
hst = link.open_host(f"oep://{sys.argv[3]}?via=tcp:{sys.argv[1]}")
try:
    core.take(hst, 30_000, owner="ch32rv broker test")
    seen = []
    def steps(wait):
        for _ in range(3):
            seen.append(hst.clock_best(2).uptime_ns)
            wait(0.1)
    def whole(**how):
        for _ in range(5):
            seen.clear()
            res = acquire.capture(hst, acquire.Request([("A", "GPIO10")], 10_000, 0, mode="stream",
                                                       spool_dir=sys.argv[2], **how))
            if res.complete:
                break
        return res
    res = whole(during=steps)
    n = sum(p.channels[0].n for p in res.parts)
    assert res.complete and res.parts and n > 0, (res.lost, len(res.parts), n)
    assert len(seen) == 3 and seen == sorted(seen), seen
    again = whole(duration_s=0.1)
    assert again.complete, again.lost
    print("STREAMED", n)
finally:
    hst.end()
    hst.link.close()
"#;
    let out = uv::uv_run(&dir)
        .args([
            "python",
            "-c",
            script,
            ep.as_str(),
            &spool.to_string_lossy(),
            unit.as_str(),
        ])
        .output()
        .unwrap();
    drop(first);
    let _ = std::fs::remove_dir_all(&spool);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && stdout.contains("STREAMED"),
        "stdout: {stdout}\nstderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}
