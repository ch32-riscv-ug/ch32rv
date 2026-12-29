//! en: A standard error that never makes the writer wait.
//! ja: 書く側を待たせない標準エラー。

use std::fs::File;
use std::io::{self, PipeWriter, Read, Write};
use std::mem::ManuallyDrop;
use std::os::windows::io::{AsRawHandle, FromRawHandle, RawHandle};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE, SetStdHandle};

/// Standard error while [`unblocked_stderr`] is in effect.
#[derive(Debug)]
pub struct UnblockedStderr {
    original: usize,
    pipe: PipeWriter,
    written: Receiver<()>,
}

/// en: From here on, what goes to standard error is taken at once and handed on by a thread. GDB
/// gives the server it starts a pipe of 256 bytes for it and, once its first wait for an answer has
/// run out, reads the answer only: a server with more than that to say waited for GDB, and GDB for
/// the server (a CH32V006 on Windows, found by [dev-win]).
/// ja: ここから先、標準エラーへの出力はすぐ受け取り、thread が渡す。GDB は起動したサーバーに 256
/// バイトのパイプを渡し、最初の返事の待ちが切れた後は返事しか読まない。それより多く書くサーバーと GDB が
/// 互いに待ち続けた。
pub fn unblocked_stderr() -> io::Result<UnblockedStderr> {
    // SAFETY: takes a constant, returns a handle this process already has.
    let original = unsafe { GetStdHandle(STD_ERROR_HANDLE) };
    if original.is_null() || original == INVALID_HANDLE_VALUE {
        return Err(io::Error::from(io::ErrorKind::NotFound));
    }
    let original = original as usize;
    let (mut from, pipe) = io::pipe()?;
    let (say, said) = channel::<Vec<u8>>();
    let (end, written) = channel();
    std::thread::spawn(move || {
        let mut b = [0u8; 4096];
        while let Ok(n) = from.read(&mut b) {
            if n == 0 || say.send(b[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    std::thread::spawn(move || {
        // SAFETY: the process's own standard error, open as long as the process; never closed here.
        let mut to = ManuallyDrop::new(unsafe { File::from_raw_handle(original as RawHandle) });
        for text in said {
            if to.write_all(&text).is_err() {
                break;
            }
        }
        let _ = end.send(());
    });
    // SAFETY: the handle is open until `finish` has put the original one back.
    if unsafe { SetStdHandle(STD_ERROR_HANDLE, pipe.as_raw_handle()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(UnblockedStderr {
        original,
        pipe,
        written,
    })
}

impl UnblockedStderr {
    /// Put the original back and wait up to `wait` for what was said to be handed on; false when
    /// it was not (nobody reads it).
    pub fn finish(self, wait: Duration) -> bool {
        // SAFETY: the handle that was standard error before, still open.
        unsafe { SetStdHandle(STD_ERROR_HANDLE, self.original as RawHandle) };
        drop(self.pipe);
        self.written.recv_timeout(wait).is_ok()
    }
}
