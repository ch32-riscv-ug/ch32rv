//! en: A `gdb --pipe` that cannot start ends so that GDB can still read why.
//! ja: 始められない `gdb --pipe` は、GDB が理由を読める終わり方をする。
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};

/// GDB starts a pipe target on a socket pair and speaks first. An end with that unread is
/// ECONNRESET to GDB, which then does not look at stderr.
#[test]
fn what_gdb_said_is_read_before_a_failed_start_ends() {
    let (mut gdb, ours) = UnixStream::pair().unwrap();
    gdb.write_all(b"+$qSupported:swbreak+#8a").unwrap();
    let out: OwnedFd = ours.try_clone().unwrap().into();
    let child = Command::new(env!("CARGO_BIN_EXE_ch32rv"))
        .args(["gdb", "--pipe", "--probe"])
        .arg("oep://0123456789ab?via=tcp:127.0.0.1:1")
        .stdin(Stdio::from(OwnedFd::from(ours)))
        .stdout(Stdio::from(out))
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut said = Vec::new();
    let end = gdb.read_to_end(&mut said);
    let done = child.wait_with_output().unwrap();
    assert!(end.is_ok(), "GDB sees {end:?}");
    assert!(said.is_empty(), "not GDB's protocol: {said:?}");
    assert!(!done.status.success());
    let stderr = String::from_utf8_lossy(&done.stderr);
    assert!(stderr.contains("error["), "{stderr}");
}
