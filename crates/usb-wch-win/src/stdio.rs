//! en: Starting a long-lived child without handing it this process's standard handles. Windows'
//! CreateProcess (as `std::process::Command` calls it, inheriting handles) passes every
//! inheritable handle on, `Stdio::null()` notwithstanding: a detached child (the OEP probe's
//! broker) kept the caller's stdout pipe open, so a caller reading to its end (arduino-cli, a
//! test's `.output()`) waited until the child ended. `std` duplicates the handles it gives a
//! child's stdio, so clearing the originals' inherit flag does not change other children.
//! ja: 長く生きる子に、このプロセスの標準ハンドルを渡さずに起動する。Windows の CreateProcess は
//! 継承可能なハンドルを全部渡す(`Stdio::null()` でも)。切り離した子(OEP のブローカー)が呼び出し元の
//! stdout のパイプを握り、終わりまで読む呼び出し元(arduino-cli、テストの `.output()`)が子の終了まで
//! 待たされていた。`std` は子の stdio に渡すハンドルを複製するので、元の継承フラグを外しても他の子は
//! 変わらない。

use windows_sys::Win32::Foundation::{
    GetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation,
};
use windows_sys::Win32::System::Console::{
    GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
};

/// en: Run `f` (a spawn) with this process's stdin / stdout / stderr not inheritable, then put
/// their flags back. ja: 標準ハンドルを継承させない間に `f`(起動)を走らせ、フラグを戻す。
pub fn without_inherited_std_handles<R>(f: impl FnOnce() -> R) -> R {
    let mut cleared: Vec<HANDLE> = Vec::new();
    for id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: GetStdHandle takes a constant id and returns a handle or null / invalid.
        let h = unsafe { GetStdHandle(id) };
        if h.is_null() || h == INVALID_HANDLE_VALUE || cleared.contains(&h) {
            continue;
        }
        let mut flags = 0u32;
        // SAFETY: `h` is this process's standard handle; `flags` is a valid out pointer.
        let inheritable =
            unsafe { GetHandleInformation(h, &mut flags) } != 0 && flags & HANDLE_FLAG_INHERIT != 0;
        // SAFETY: as above; only the inherit flag is changed.
        if inheritable && unsafe { SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0) } != 0 {
            cleared.push(h);
        }
    }
    let r = f();
    for h in cleared {
        // SAFETY: the same handle, its inherit flag put back as it was.
        unsafe { SetHandleInformation(h, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) };
    }
    r
}
