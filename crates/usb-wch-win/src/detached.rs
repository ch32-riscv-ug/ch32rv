//! en: A process that outlives this one and holds none of its handles.
//! ja: このプロセスより長く生き、その handle を 1 つも持たないプロセス。

use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::System::Threading::{
    CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, CreateProcessW, DETACHED_PROCESS,
    PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOW, WaitForSingleObject,
};

/// A process started by [`spawn_detached`].
#[derive(Debug)]
pub struct Detached(HANDLE);

impl Detached {
    /// `Some` once it has ended (the name and shape of `std::process::Child`'s).
    pub fn try_wait(&mut self) -> io::Result<Option<()>> {
        // SAFETY: the handle is this value's own and open.
        let ended = unsafe { WaitForSingleObject(self.0, 0) } == WAIT_OBJECT_0;
        Ok(ended.then_some(()))
    }
}

impl Drop for Detached {
    fn drop(&mut self) {
        // SAFETY: the handle is this value's own, closed once. The process goes on.
        unsafe { CloseHandle(self.0) };
    }
}

/// en: Start `exe` with no console, no standard handles and no inherited handle. `std::process`
/// passes on every inheritable handle, and not only the standard ones: GDB leaves its own output
/// pipe open in the server it starts, and a broker that held it kept GDB's caller waiting for 3 s
/// after GDB's end (found by [dev-win]). `breakaway` asks to leave the job this process is in, which
/// a job may refuse (ERROR_ACCESS_DENIED).
/// ja: console も標準 handle も、受け継ぐ handle も無しで `exe` を起動する。`std::process` は標準のもの
/// 以外も、継承できる handle を全部渡す。GDB は起動したサーバーに自分の出力のパイプも残すので、それを
/// 持ったブローカーが、GDB の終了後も呼び出し側を 3 秒待たせていた。`breakaway` は job から抜ける
/// 要求(job が断ることがある)。
pub fn spawn_detached(exe: &Path, args: &[String], breakaway: bool) -> io::Result<Detached> {
    let wide = |s: &std::ffi::OsStr| s.encode_wide().chain([0]).collect::<Vec<u16>>();
    let program = wide(exe.as_os_str());
    let name = exe.to_string_lossy();
    let line = crate::cmdline::join([&*name].into_iter().chain(args.iter().map(String::as_str)));
    let mut line = wide(line.as_ref());
    let mut flags = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
    if breakaway {
        flags |= CREATE_BREAKAWAY_FROM_JOB;
    }
    let startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        // Named and null: none, instead of this process's.
        dwFlags: STARTF_USESTDHANDLES,
        ..Default::default()
    };
    let mut made = PROCESS_INFORMATION::default();
    // SAFETY: both strings are NUL-terminated and outlive the call, the command line is writable,
    // and the two structures are valid for it.
    let ok = unsafe {
        CreateProcessW(
            program.as_ptr(),
            line.as_mut_ptr(),
            null(),
            null(),
            0,
            flags,
            null_mut(),
            null(),
            &startup,
            &mut made,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the thread handle is ours and not used again.
    unsafe { CloseHandle(made.hThread) };
    Ok(Detached(made.hProcess))
}
