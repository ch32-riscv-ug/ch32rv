//! en: What GDB's pipes need from the server it starts. ja: GDB が起動するサーバーに要ること。
#![cfg(windows)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs::File;
use std::io::{Read, Write};
use std::os::windows::io::FromRawHandle;
use std::path::Path;
use std::sync::mpsc::channel;
use std::time::Duration;

use ch32rv_usb_wch_win::{spawn_detached, unblocked_stderr};
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE, SetStdHandle};
use windows_sys::Win32::System::Pipes::CreatePipe;

fn pipe(size: u32, inheritable: bool) -> (HANDLE, HANDLE) {
    let (mut r, mut w): (HANDLE, HANDLE) = (std::ptr::null_mut(), std::ptr::null_mut());
    let sa = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: std::ptr::null_mut(),
        bInheritHandle: inheritable.into(),
    };
    assert_ne!(unsafe { CreatePipe(&mut r, &mut w, &sa, size) }, 0);
    (r, w)
}

#[test]
fn a_long_word_on_stderr_does_not_wait_for_its_reader() {
    let before = unsafe { GetStdHandle(STD_ERROR_HANDLE) };
    let (r, w) = pipe(256, false);
    assert_ne!(unsafe { SetStdHandle(STD_ERROR_HANDLE, w) }, 0);
    let guard = unblocked_stderr().unwrap();
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        std::io::stderr().write_all(&[b'x'; 20_000]).unwrap();
        let _ = tx.send(());
    });
    // Nobody reads yet.
    rx.recv_timeout(Duration::from_secs(5))
        .expect("the write waited for the reader");
    let r = r as usize;
    let reader = std::thread::spawn(move || {
        let mut got = vec![0; 20_000];
        unsafe { File::from_raw_handle(r as _) }
            .read_exact(&mut got)
            .unwrap();
        got
    });
    let handed_on = guard.finish(Duration::from_secs(5));
    unsafe { SetStdHandle(STD_ERROR_HANDLE, before) };
    assert!(handed_on);
    assert_eq!(reader.join().unwrap(), [b'x'; 20_000]);
}

#[test]
fn a_detached_process_keeps_no_pipe_open() {
    let (r, w) = pipe(0, true);
    let root = std::env::var("SystemRoot").unwrap();
    let ping = Path::new(&root).join("System32").join("ping.exe");
    let args = ["-n", "6", "127.0.0.1"].map(str::to_owned);
    let mut child = spawn_detached(&ping, &args, false).unwrap();
    drop(unsafe { File::from_raw_handle(w) });
    let (tx, rx) = channel();
    let r = r as usize;
    std::thread::spawn(move || {
        let mut rest = Vec::new();
        let n = unsafe { File::from_raw_handle(r as _) }.read_to_end(&mut rest);
        let _ = tx.send(n.unwrap());
    });
    let end = rx.recv_timeout(Duration::from_secs(2));
    let runs = child.try_wait().unwrap().is_none();
    assert_eq!(end, Ok(0), "the pipe stayed open");
    assert!(runs, "ping ended early: nothing was tested");
}
