//! en: The drive letters of removable drives, for a bootloader that is a USB drive (UF2).
//! ja: リムーバブルドライブのドライブ文字(USB のドライブとして出る bootloader、UF2 のため)。

use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives};
use windows_sys::Win32::System::Diagnostics::Debug::{SEM_FAILCRITICALERRORS, SetErrorMode};

/// `GetDriveTypeW`'s DRIVE_REMOVABLE.
const REMOVABLE: u32 = 2;

/// en: `E:\` and the like: every removable drive but the floppy letters A and B. This process
/// then gets an error, not a system dialog, from a drive with no medium (a card reader).
/// ja: `E:\` など、リムーバブルドライブの全部(A と B は除く)。以後このプロセスは、メディアの無い
/// ドライブ(カードリーダー)でシステムのダイアログを出さず、エラーを受け取る。
pub fn removable_drives() -> Vec<String> {
    // SAFETY: both take no pointer; SetErrorMode only changes this process's error mode.
    let mask = unsafe {
        SetErrorMode(SEM_FAILCRITICALERRORS);
        GetLogicalDrives()
    };
    (b'C'..=b'Z')
        .filter(|l| mask & (1 << (l - b'A')) != 0)
        .map(|l| format!("{}:\\", char::from(l)))
        .filter(|root| {
            let wide: Vec<u16> = root.encode_utf16().chain([0]).collect();
            // SAFETY: `wide` is NUL-terminated and lives through the call.
            unsafe { GetDriveTypeW(wide.as_ptr()) == REMOVABLE }
        })
        .collect()
}
