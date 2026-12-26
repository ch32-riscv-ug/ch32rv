//! en: `ch32rv arduino monitor` on an OEP probe's serial port (the fake probe's pty), the test
//! playing arduino-cli: a debug source goes through the probe's broker to its console stream, a
//! wrong `chip` fails OPEN, and closing stdin ends it and its broker. The locked virtual backend is required.
//! ja: OEP の probe の serial port での `arduino monitor`(試験が arduino-cli の役)。
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;
#[path = "../../crates/oep/tests/virtual_bench/uv.rs"]
mod uv;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

struct Kill(Child);

impl Drop for Kill {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn fake_pty(args: &[&str]) -> Option<(Kill, String)> {
    let dir = uv::client_dir()?;
    let mut child = uv::uv_run(&dir)
        .args(["python", "-m", "oep_client.virtual_bench_serve", "--pty"])
        .args(args)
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

struct Monitor {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
}

impl Monitor {
    fn start() -> Self {
        Self::start_with(&[])
    }

    /// With global options before the subcommand (`--chip`, ...).
    fn start_with(global: &[&str]) -> Self {
        let mut child = uv::with_runtime(Command::new(env!("CARGO_BIN_EXE_ch32rv")))
            .args(global)
            .args(["arduino", "monitor", "--protocol", "serial"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Monitor {
            child,
            stdin,
            stdout,
        }
    }

    fn cmd(&mut self, line: &str) -> serde_json::Value {
        let i = self.stdin.as_mut().unwrap();
        writeln!(i, "{line}").unwrap();
        i.flush().unwrap();
        let mut out = String::new();
        self.stdout.read_line(&mut out).unwrap();
        serde_json::from_str(&out).unwrap()
    }
}

#[test]
#[cfg_attr(
    windows,
    ignore = "the virtual probe's serial port is a pty (Unix only)"
)]
fn a_debug_source_streams_the_oep_console_through_the_broker() {
    let Some((_fake, pty)) = fake_pty(&[
        "--target-id",
        "0x20310500",
        "--console",
        "uptime %d\r\n",
        "--every",
        "50",
    ]) else {
        return;
    };
    // A wrong board chip (`--chip`) fails OPEN, before anything streams.
    let mut wrong = Monitor::start_with(&["--chip", "CH32X035"]);
    wrong.cmd("HELLO 1 \"test\"");
    assert_eq!(wrong.cmd("CONFIGURE source dmseq")["message"], "OK");
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let at = l.local_addr().unwrap();
    let r = wrong.cmd(&format!("OPEN {at} {pty}"));
    if r["error"] == true {
        assert!(r["message"].as_str().unwrap().contains("conflicts"), "{r}");
    } else {
        // On a busy PC the attach can outlast the time OPEN waits for it: OPEN then answers OK,
        // and the reason comes as data before the monitor ends.
        let (mut sock, _) = l.accept().unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        let mut said = String::new();
        sock.read_to_string(&mut said).unwrap();
        assert!(said.contains("still connecting"), "{r} {said}");
        assert!(said.contains("conflicts"), "{said}");
        assert!(!said.contains("uptime"), "{said}");
    }
    drop(wrong);

    let mut m = Monitor::start();
    m.cmd("HELLO 1 \"test\"");
    assert_eq!(m.cmd("CONFIGURE source dmseq")["message"], "OK");
    // A `chip` an IDE saved from an older ch32rv is taken and ignored.
    assert_eq!(m.cmd("CONFIGURE chip CH32X035")["message"], "OK");
    // A fresh listener per OPEN, as arduino-cli makes one: the monitor connects before its
    // source opens, so the failed OPEN left a connection on the first.
    drop(l);
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let at = l.local_addr().unwrap();
    let t0 = Instant::now();
    let r = m.cmd(&format!("OPEN {at} {pty}"));
    assert_eq!(r["message"], "OK", "{r}");
    // Well inside arduino-cli's wait, broker start included.
    assert!(t0.elapsed() < Duration::from_secs(3));
    let (mut sock, _) = l.accept().unwrap();
    sock.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let mut got = Vec::new();
    let mut buf = [0u8; 256];
    while !String::from_utf8_lossy(&got).contains("uptime") {
        let n = sock.read(&mut buf).unwrap();
        assert!(n > 0, "the monitor closed");
        got.extend_from_slice(&buf[..n]);
    }
    // No WCH-Link here: no clock caveat.
    assert!(!String::from_utf8_lossy(&got).contains("clock"));

    // Closing stdin ends the monitor, and with its only client gone, the broker.
    drop(m.stdin.take());
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if m.child.try_wait().unwrap().is_some() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the monitor did not end on stdin EOF"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    // The broker lingers 3 s after its last client (an IDE's monitor-then-upload), then ends.
    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        let out = uv::with_runtime(Command::new(env!("CARGO_BIN_EXE_ch32rv")))
            .args(["broker", "endpoint", "--probe", pty.as_str(), "--json"])
            .output()
            .unwrap();
        let v: serde_json::Value = common::envelope(&out.stdout);
        if v["result"]["endpoint"].is_null() {
            break;
        }
        assert!(Instant::now() < deadline, "the broker outlived the monitor");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
#[cfg_attr(
    windows,
    ignore = "the virtual probe's serial port is a pty (Unix only)"
)]
fn fixture_uart_streams_at_the_monitors_baud() {
    let Some((_fake, pty)) = fake_pty(&[
        "--uart-rx",
        "rx %d\r\n",
        "--every",
        "50",
        // The UART's pins by the port's labels: ch32rv plans them before configure.
        "--label",
        "22=v003.rx",
        "--label",
        "21=v003.tx",
    ]) else {
        return;
    };
    let mut m = Monitor::start();
    m.cmd("HELLO 1 \"test\"");
    assert_eq!(m.cmd("CONFIGURE source fixture-uart")["message"], "OK");
    assert_eq!(m.cmd("CONFIGURE baudrate 115200")["message"], "OK");
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let at = l.local_addr().unwrap();
    let r = m.cmd(&format!("OPEN {at} {pty}"));
    assert_eq!(r["message"], "OK", "{r}");
    let (mut sock, _) = l.accept().unwrap();
    sock.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let read_until = |sock: &mut std::net::TcpStream, what: &str| {
        let mut got = Vec::new();
        let mut buf = [0u8; 256];
        while !String::from_utf8_lossy(&got).contains(what) {
            let n = sock.read(&mut buf).unwrap();
            assert!(n > 0, "the monitor closed");
            got.extend_from_slice(&buf[..n]);
        }
    };
    read_until(&mut sock, "rx ");
    // The baud changes while open (configure again), and the stream goes on.
    assert_eq!(m.cmd("CONFIGURE baudrate 9600")["message"], "OK");
    read_until(&mut sock, "rx ");
    // Input goes to the UART's TX without breaking the stream.
    sock.write_all(b"hello\n").unwrap();
    read_until(&mut sock, "rx ");
    drop(m.stdin.take());
    let _ = m.child.wait();
}

#[test]
#[cfg_attr(
    windows,
    ignore = "the virtual probe's serial port is a pty (Unix only)"
)]
fn the_cli_monitor_streams_an_oep_console() {
    let Some((_fake, pty)) = fake_pty(&[
        "--target-id",
        "0x20310500",
        "--console",
        "uptime %d\r\n",
        "--every",
        "50",
    ]) else {
        return;
    };
    let out = uv::with_runtime(Command::new(env!("CARGO_BIN_EXE_ch32rv")))
        .args([
            "monitor",
            "--source",
            "dmseq",
            "--probe",
            pty.as_str(),
            "--duration",
            "1",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("uptime"));
}

#[test]
#[cfg_attr(
    windows,
    ignore = "the virtual probe's serial port is a pty (Unix only)"
)]
fn uart_on_an_oep_probe_says_so_and_rtt_looks_for_the_block() {
    // "uart" is not an OEP probe's source: capability-unsupported (24) with what to use, not
    // device-not-found from a WCH-Link lookup. rtt is run by ch32rv over the probe's riscv-dm;
    // the fake target's RAM holds no control block, so it says that.
    let Some((_fake, pty)) = fake_pty(&["--target-id", "0x20310500"]) else {
        return;
    };
    let run = |source: &str| {
        let out = uv::with_runtime(Command::new(env!("CARGO_BIN_EXE_ch32rv")))
            .args(["monitor", "--source", source, "--duration", "1"])
            .args(["--probe", pty.as_str(), "--json"])
            .output()
            .unwrap();
        let v: serde_json::Value = common::envelope(&out.stdout);
        (out.status.code(), v)
    };
    let (code, v) = run("uart");
    assert_eq!(code, Some(24), "{v}");
    assert_eq!(v["error"]["kind"], "capability-unsupported", "{v}");
    let (_, v) = run("rtt");
    assert!(
        v["error"]["msg"]
            .as_str()
            .unwrap_or("")
            .contains("RTT control block"),
        "{v}"
    );
}

#[test]
fn describe_offers_source_and_the_uart_line_settings_only() {
    let mut m = Monitor::start();
    m.cmd("HELLO 1 \"test\"");
    let d = m.cmd("DESCRIBE");
    let p = &d["port_description"]["configuration_parameters"];
    let mut keys: Vec<&str> = p.as_object().unwrap().keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(keys, ["baudrate", "dtr", "rts", "source"]);
    assert_eq!(p["source"]["label"], "Monitor Source");
    assert_eq!(p["baudrate"]["label"], "Baud Rate (UART)");
    assert_eq!(p["dtr"]["label"], "DTR (UART)");
    assert_eq!(p["rts"]["label"], "RTS (UART)");
    // What an IDE saved from an older ch32rv still opens: taken and ignored.
    assert_eq!(m.cmd("CONFIGURE chip CH32V305RBT6")["message"], "OK");
    assert_eq!(m.cmd("CONFIGURE speed low")["message"], "OK");
}

#[test]
#[cfg_attr(
    windows,
    ignore = "the virtual probe's serial port is a pty (Unix only)"
)]
fn the_monitor_attaches_again_after_the_probe_loses_the_line() {
    // P1 (oep-if-debug §2): a probe no longer wakes a live line on its own; it closes the
    // connection and its console stream (mark detail 4). The monitor sees the stream closed when
    // it goes quiet, attaches again and reopens the console, and the output goes on. The fake's
    // `lose` line plays the lost line.
    let Some((mut fake, pty)) = fake_pty(&[
        "--target-id",
        "0x20310500",
        "--console",
        "uptime %d\r\n",
        "--every",
        "50",
    ]) else {
        return;
    };
    let mut m = Monitor::start();
    m.cmd("HELLO 1 \"test\"");
    assert_eq!(m.cmd("CONFIGURE source dmseq")["message"], "OK");
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let at = l.local_addr().unwrap();
    let r = m.cmd(&format!("OPEN {at} {pty}"));
    assert_eq!(r["message"], "OK", "{r}");
    let (mut sock, _) = l.accept().unwrap();
    sock.set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    let mut buf = [0u8; 512];
    let mut read_for = |sock: &mut std::net::TcpStream, d: Duration| {
        let mut got = Vec::new();
        let end = Instant::now() + d;
        while Instant::now() < end {
            if let Ok(n) = sock.read(&mut buf) {
                got.extend_from_slice(&buf[..n]);
            }
        }
        String::from_utf8_lossy(&got).into_owned()
    };
    assert!(read_for(&mut sock, Duration::from_secs(1)).contains("uptime"));
    {
        let i = fake.0.stdin.as_mut().unwrap();
        writeln!(i, "lose").unwrap();
        i.flush().unwrap();
    }
    // The stream closed; once quiet for a second the monitor finds it and attaches again.
    let _ = read_for(&mut sock, Duration::from_millis(1500));
    let after = read_for(&mut sock, Duration::from_secs(3));
    assert!(
        after.contains("uptime"),
        "no output after the lost line: {after:?}"
    );
    drop(m.stdin.take());
}

#[test]
#[cfg_attr(
    windows,
    ignore = "the virtual probe's serial port is a pty (Unix only)"
)]
fn plain_monitor_on_an_oep_probe_reads_the_targets_console() {
    // `ch32rv monitor` with no --source on an OEP probe: the target's console by dmseq (on a
    // WCH-Link the default stays uart).
    let Some((_fake, pty)) = fake_pty(&[
        "--target-id",
        "0x20310500",
        "--console",
        "uptime %d\r\n",
        "--every",
        "50",
    ]) else {
        return;
    };
    let out = uv::with_runtime(std::process::Command::new(env!("CARGO_BIN_EXE_ch32rv")))
        .args(["monitor", "--probe", pty.as_str(), "--duration", "2"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(stdout.contains("uptime"), "{stdout:?} / {stderr}");
    assert!(stderr.contains("monitor: dm"), "{stderr}");
}

#[test]
fn the_arduino_monitor_opens_a_tcp_port() {
    // An address `oep://<unit>?via=tcp:<host>:<port>` (a probe on Wi-Fi): OPEN resolves it as --probe
    // does and meets the probe's broker (keyed by the unit id the probe describes), and the
    // console streams. The bench saw OPEN wait for a broker under another key (2026-10-07).
    let Some(dir) = uv::client_dir() else {
        return;
    };
    let unit = format!("{:08x}cafe", std::process::id());
    let mut child = uv::uv_run(&dir)
        .args([
            "python",
            "-m",
            "oep_client.virtual_bench_serve",
            "--tcp",
            "0",
        ])
        .args(["--unit-id", &unit])
        .args(["--target-id", "0x20310500"])
        .args(["--console", "uptime %d\r\n", "--every", "50"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    // Kept open: the virtual bench writes on, and a closed pipe would end it.
    let mut out = BufReader::new(child.stdout.take().unwrap());
    out.read_line(&mut line).unwrap();
    let _bench = Kill(child);
    let port = line.trim().strip_prefix("PORT ").unwrap().to_owned();
    for address in [
        format!("oep://{unit}/x035?via=tcp:127.0.0.1:{port}"),
        format!(
            "oep://{}/X035?via=tcp:127.0.0.1:{port}",
            unit.to_ascii_uppercase()
        ),
    ] {
        let mut m = Monitor::start();
        m.cmd("HELLO 1 \"test\"");
        assert_eq!(m.cmd("CONFIGURE source dmseq")["message"], "OK");
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let at = l.local_addr().unwrap();
        let r = m.cmd(&format!("OPEN {at} {address}"));
        assert_eq!(r["message"], "OK", "{address}: {r}");
        let (mut sock, _) = l.accept().unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut got = Vec::new();
        let mut buf = [0u8; 256];
        while !String::from_utf8_lossy(&got).contains("uptime") {
            let n = sock.read(&mut buf).unwrap();
            assert!(n > 0, "the monitor closed");
            got.extend_from_slice(&buf[..n]);
        }
        drop(m.stdin.take());
        let _ = m.child.wait();
    }
    drop(out);
}

/// A virtual probe on TCP with a dmseq console ("uptime") and a fixture UART ("rx"), its address,
/// and its stdout (kept open: a closed pipe would end it). `tag` tells the tests' probes apart.
fn fake_tcp(tag: &str) -> Option<(Kill, String, String, BufReader<ChildStdout>)> {
    let dir = uv::client_dir()?;
    let unit = format!("{:08x}{tag}", std::process::id());
    let mut child = uv::uv_run(&dir)
        .args([
            "python",
            "-m",
            "oep_client.virtual_bench_serve",
            "--tcp",
            "0",
        ])
        .args(["--unit-id", &unit])
        .args(["--target-id", "0x20310500"])
        .args(["--console", "uptime %d\r\n", "--every", "50"])
        .args(["--uart-rx", "rx %d\r\n"])
        .args(["--label", "22=v003.rx", "--label", "21=v003.tx"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    out.read_line(&mut line).unwrap();
    let port = line.trim().strip_prefix("PORT ").unwrap().to_owned();
    let address = format!("oep://{unit}?via=tcp:127.0.0.1:{port}");
    Some((Kill(child), format!("127.0.0.1:{port}"), address, out))
}

/// Another host's session on the probe at `at`, as `oep-client` holds one while it writes a chip.
fn hold(at: &str) -> ch32rv_oep::session::Probe {
    let link = ch32rv_oep::link::open_tcp(at).unwrap();
    let mut p = ch32rv_oep::session::Probe::connect(link).unwrap();
    let sid = ch32rv_oep::session::random_session_id();
    p.open(sid, 60_000, false, Some("rp2 flash")).unwrap();
    p
}

/// Read `sock` until `what` came; everything read.
fn read_until(sock: &mut std::net::TcpStream, what: &str, within: Duration) -> String {
    sock.set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    let mut got = Vec::new();
    let mut buf = [0u8; 512];
    let end = Instant::now() + within;
    while !String::from_utf8_lossy(&got).contains(what) {
        assert!(
            Instant::now() < end,
            "no {what:?} in {:?}",
            String::from_utf8_lossy(&got)
        );
        match sock.read(&mut buf) {
            Ok(0) => panic!("the monitor closed: {:?}", String::from_utf8_lossy(&got)),
            Ok(n) => got.extend_from_slice(&buf[..n]),
            Err(_) => {}
        }
    }
    String::from_utf8_lossy(&got).into_owned()
}

#[test]
fn the_monitor_waits_for_a_probe_another_session_holds() {
    // A test's oep-client was writing another chip through the same probe when the monitor
    // opened: the monitor gave up after --lock-timeout and ended ([core] 2026-12-26). It says who
    // has the probe, once, and its output follows when the probe is free - with the source named
    // and with `auto`, which opened all the same and stayed silent for good.
    for (source, tag, line) in [("dmseq", "0a1d", "uptime "), ("auto", "0a1e", "rx ")] {
        let Some((_fake, at, address, _out)) = fake_tcp(tag) else {
            return;
        };
        let mut holder = hold(&at);
        let mut m = Monitor::start_with(&["--lock-timeout", "1"]);
        m.cmd("HELLO 1 \"test\"");
        assert_eq!(
            m.cmd(&format!("CONFIGURE source {source}"))["message"],
            "OK"
        );
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let t0 = Instant::now();
        let r = m.cmd(&format!("OPEN {} {address}", l.local_addr().unwrap()));
        assert_eq!(r["message"], "OK", "{source}: {r}");
        assert!(t0.elapsed() < Duration::from_secs(9), "{source}");
        let (mut sock, _) = l.accept().unwrap();
        let said = read_until(
            &mut sock,
            "waiting: another session holds the probe (rp2 flash); the output follows when it is free",
            Duration::from_secs(10),
        );
        assert!(!said.contains("stopped"), "{source}: {said}");

        // Another command meanwhile has its own --lock-timeout, not what is left of the monitor's.
        let t0 = Instant::now();
        let out = uv::with_runtime(Command::new(env!("CARGO_BIN_EXE_ch32rv")))
            .args(["target", "info", "--probe", &address, "--json"])
            .args(["--lock-timeout", "3"])
            .output()
            .unwrap();
        let v: serde_json::Value = common::envelope(&out.stdout);
        assert_eq!(out.status.code(), Some(13), "{source}: {v}");
        let took = t0.elapsed();
        assert!(
            took >= Duration::from_millis(2900) && took < Duration::from_secs(8),
            "{source}: {took:?}"
        );

        holder.end().unwrap();
        let after = read_until(&mut sock, line, Duration::from_secs(15));
        assert!(!after.contains("waiting: "), "{source}: {after}");
        assert!(!after.contains("stopped"), "{source}: {after}");
        drop(m.stdin.take());
        assert_eq!(m.child.wait().unwrap().code(), Some(0), "{source}");
    }
}

#[test]
fn the_monitor_closed_while_it_waits_ends_at_once() {
    let Some((_fake, at, address, _out)) = fake_tcp("0a1f") else {
        return;
    };
    let _holder = hold(&at);
    let mut m = Monitor::start_with(&["--lock-timeout", "1"]);
    m.cmd("HELLO 1 \"test\"");
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let r = m.cmd(&format!("OPEN {} {address}", l.local_addr().unwrap()));
    assert_eq!(r["message"], "OK", "{r}");
    let t0 = Instant::now();
    assert_eq!(m.cmd("CLOSE")["message"], "OK");
    drop(m.stdin.take());
    assert_eq!(m.child.wait().unwrap().code(), Some(0));
    assert!(t0.elapsed() < Duration::from_secs(4), "{:?}", t0.elapsed());
}

#[test]
fn the_cli_monitor_gives_up_after_lock_timeout_with_exit_13() {
    let Some((_fake, at, address, _out)) = fake_tcp("0a20") else {
        return;
    };
    let _holder = hold(&at);
    for source in ["dmseq", "auto"] {
        let out = uv::with_runtime(Command::new(env!("CARGO_BIN_EXE_ch32rv")))
            .args(["monitor", "--source", source, "--probe", &address])
            .args(["--lock-timeout", "1", "--duration", "1", "--json"])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let v: serde_json::Value = common::envelope(&out.stdout);
        assert_eq!(out.status.code(), Some(13), "{source}: {v}");
        assert_eq!(v["error"]["kind"], "device-busy", "{source}: {v}");
    }
}

#[test]
fn a_monitor_that_cannot_go_on_ends_with_a_failure_code() {
    // The probe goes while the monitor reads it: the reason as data, and a code that is not 0.
    let Some((fake, _at, address, _out)) = fake_tcp("0a21") else {
        return;
    };
    let mut m = Monitor::start();
    m.cmd("HELLO 1 \"test\"");
    assert_eq!(m.cmd("CONFIGURE source dmseq")["message"], "OK");
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let r = m.cmd(&format!("OPEN {} {address}", l.local_addr().unwrap()));
    assert_eq!(r["message"], "OK", "{r}");
    let (mut sock, _) = l.accept().unwrap();
    read_until(&mut sock, "uptime", Duration::from_secs(10));
    drop(fake);
    read_until(&mut sock, "stopped: ", Duration::from_secs(30));
    assert_eq!(m.child.wait().unwrap().code(), Some(40));
}
