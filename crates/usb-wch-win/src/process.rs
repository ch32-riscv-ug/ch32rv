//! en: Whether another process still runs, for a record that names the process that wrote it.
//! ja: ほかのプロセスがまだ動いているか(書いたプロセスの pid を持つ記録のため)。

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_INVALID_PARAMETER, GetLastError, WAIT_OBJECT_0,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, WaitForSingleObject,
};

/// en: False only when `pid` is known to be gone: no such process, or one that has ended and is
/// kept by a handle someone holds. One that may not be opened (another user's) counts as running.
/// ja: `pid` が居ないと分かるときだけ false(存在しない、または終了済みで handle だけ残っている)。
/// 開く権限の無いもの(ほかの利用者の)は動いているとみなす。
pub fn process_alive(pid: u32) -> bool {
    // SAFETY: no pointer is passed; the handle is used only while open and closed once.
    unsafe {
        let h = OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            pid,
        );
        if h.is_null() {
            return GetLastError() != ERROR_INVALID_PARAMETER;
        }
        let ended = WaitForSingleObject(h, 0) == WAIT_OBJECT_0;
        CloseHandle(h);
        !ended
    }
}
