//! en: UF2 bootloaders' USB drives on this machine: mass storage whose root holds `INFO_UF2.TXT`
//! (Microsoft's UF2 specification), found among the mounted drives. Linux also tells the USB
//! position of each, from sysfs, and shows a small USB drive nothing has mounted yet.
//! ja: UF2 の bootloader の USB ドライブ(根に `INFO_UF2.TXT` のある mass storage)を、マウント済みの
//! ものから探す。Linux では sysfs から USB の位置も分かり、まだマウントされていない小さな USB の
//! ドライブも見える。

use std::io::Read;
use std::path::{Path, PathBuf};

/// What a UF2 bootloader says of itself in `INFO_UF2.TXT`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Info {
    pub model: String,
    pub board_id: String,
    /// TinyUF2: the bytes of code flash from its start, bootloader and application alike.
    pub flash_size: Option<u32>,
}

impl Info {
    fn parse(text: &str) -> Info {
        let field = |name: &str| {
            text.lines()
                .filter_map(|l| l.split_once(':'))
                .find(|(k, _)| k.trim().eq_ignore_ascii_case(name))
                .map(|(_, v)| v.trim().to_owned())
                .unwrap_or_default()
        };
        Info {
            model: field("Model"),
            board_id: field("Board-ID"),
            flash_size: field("Flash Size")
                .strip_prefix("0x")
                .and_then(|v| v.split_whitespace().next())
                .and_then(|v| u32::from_str_radix(v, 16).ok()),
        }
    }

    fn read(root: &Path) -> Option<Info> {
        let mut text = Vec::new();
        std::fs::File::open(root.join("INFO_UF2.TXT"))
            .ok()?
            .take(4096)
            .read_to_end(&mut text)
            .ok()?;
        Some(Info::parse(&String::from_utf8_lossy(&text)))
    }
}

/// One drive: a UF2 bootloader's when `info` is there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Drive {
    /// The USB position, where the OS tells it (Linux).
    pub topology: Option<String>,
    /// What to call it: `/dev/sda`, `/Volumes/XIAO035BOOT`, `E:\`.
    pub name: String,
    /// Where it is mounted.
    pub root: Option<PathBuf>,
    pub info: Option<Info>,
    /// Its SCSI inquiry names a UF2 bootloader (Linux): known before it is mounted.
    pub says_uf2: bool,
}

impl Drive {
    /// en: The first block of `CURRENT.UF2`, the flash as it is now: the family and the first
    /// address of what the bootloader takes. Not every UF2 bootloader has the file.
    /// ja: `CURRENT.UF2`(今のフラッシュ)の最初の block。受ける family と、スケッチの先頭番地。
    pub(crate) fn takes(&self) -> Option<ch32rv_flash::Uf2Head> {
        let mut block = [0u8; 512];
        std::fs::File::open(self.root.as_ref()?.join("CURRENT.UF2"))
            .ok()?
            .read_exact(&mut block)
            .ok()?;
        ch32rv_flash::uf2_head(&block)
    }

    /// Whether the drive is still there (its bootloader has not restarted).
    pub(crate) fn is_there(&self) -> bool {
        drives()
            .iter()
            .any(|d| d.name == self.name && d.topology == self.topology && d.root == self.root)
    }
}

/// Every drive of a UF2 bootloader, and on Linux the small USB drives that are not mounted.
pub(crate) fn drives() -> Vec<Drive> {
    #[cfg(target_os = "linux")]
    {
        let mounts = std::fs::read_to_string("/proc/self/mounts").unwrap_or_default();
        linux_drives(Path::new("/sys/block"), &mounts)
    }
    #[cfg(not(target_os = "linux"))]
    {
        // en: No USB drive, no volume is read (macOS asks the user before a program reads one).
        // ja: USB のドライブが無ければ、どのボリュームも読まない(macOS は読む前に利用者に尋ねる)。
        let usb: Vec<(String, String)> = ch32rv_usb::enumerate()
            .unwrap_or_default()
            .iter()
            .filter(|d| d.has_mass_storage())
            .map(|d| (d.topology(), d.product().unwrap_or("").to_owned()))
            .collect();
        if usb.is_empty() {
            return Vec::new();
        }
        let found = volumes()
            .into_iter()
            .filter_map(|root| Some((Info::read(&root)?, root)))
            .collect();
        placed(found, &usb)
    }
}

#[cfg(target_os = "macos")]
fn volumes() -> Vec<PathBuf> {
    std::fs::read_dir("/Volumes")
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .collect()
}

#[cfg(windows)]
fn volumes() -> Vec<PathBuf> {
    ch32rv_usb_wch_win::removable_drives()
        .into_iter()
        .map(PathBuf::from)
        .collect()
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn volumes() -> Vec<PathBuf> {
    Vec::new()
}

/// en: The drives with a USB position where it can be told without asking the OS which device a
/// volume is on: the one mass-storage device (`usb`: position, product) whose product the drive's
/// Model names, or the only one there is. Two boards of a kind get none.
/// ja: ドライブに USB の位置を付ける。Model に製品名が入っている mass storage が 1 つだけならそれ、
/// そもそも 1 つしか無ければそれ。同じ板が 2 枚なら付けない(どちらか言えない)。
#[cfg(any(test, not(target_os = "linux")))]
fn placed(found: Vec<(Info, PathBuf)>, usb: &[(String, String)]) -> Vec<Drive> {
    let of = |model: &str| -> Option<&String> {
        let mut named = usb
            .iter()
            .filter(|(_, product)| !product.is_empty() && model.contains(product.as_str()));
        match (named.next(), named.next(), usb) {
            (Some((t, _)), None, _) => Some(t),
            (None, _, [(t, _)]) => Some(t),
            _ => None,
        }
    };
    let positions: Vec<Option<String>> = found.iter().map(|(i, _)| of(&i.model).cloned()).collect();
    found
        .into_iter()
        .zip(&positions)
        .map(|((info, root), t)| Drive {
            // Two drives, one device: neither is known to be the one.
            topology: t
                .clone()
                .filter(|_| positions.iter().filter(|o| *o == t).count() == 1),
            name: root.display().to_string(),
            root: Some(root),
            info: Some(info),
            says_uf2: true,
        })
        .collect()
}

/// en: Larger drives are no bootloader's (theirs are made up, 4 MB to 256 MB) and are left alone,
/// asleep or not: 1 GiB in 512-byte sectors. ja: これより大きいドライブは見ない(bootloader の
/// ドライブは 4〜256 MB の見せかけ)。
#[cfg(target_os = "linux")]
const MAX_SECTORS: u64 = 1 << 21;

/// en: The USB drives under `block` (`/sys/block`), with where `mounts` (`/proc/self/mounts`) has
/// them: `<block>/sda` links into the USB device's directory, whose name is the position.
/// ja: `/sys/block` の USB のドライブと、そのマウント先。リンク先の道に USB の位置が入っている。
#[cfg(target_os = "linux")]
fn linux_drives(block: &Path, mounts: &str) -> Vec<Drive> {
    let mut out: Vec<Drive> = std::fs::read_dir(block)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let disk = e.file_name().to_string_lossy().into_owned();
            let to = std::fs::canonicalize(e.path()).ok()?;
            let topology = to
                .iter()
                .filter_map(|c| c.to_str())
                .rfind(|c| is_usb_position(c))?
                .to_owned();
            let sectors: u64 = std::fs::read_to_string(to.join("size"))
                .ok()?
                .trim()
                .parse()
                .ok()?;
            // 0: a card reader without a card.
            if sectors == 0 || sectors > MAX_SECTORS {
                return None;
            }
            let root = mount_of(&disk, mounts);
            let info = root.as_deref().and_then(Info::read);
            // Mounted, and no bootloader's.
            if root.is_some() && info.is_none() {
                return None;
            }
            let model = std::fs::read_to_string(to.join("device/model")).unwrap_or_default();
            Some(Drive {
                topology: Some(topology),
                name: format!("/dev/{disk}"),
                root,
                info,
                says_uf2: model.contains("UF2"),
            })
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// `<bus>-<ports>`, not an interface (`3-2.4:1.0`) nor a root hub (`usb3`).
#[cfg(target_os = "linux")]
fn is_usb_position(name: &str) -> bool {
    name.split_once('-').is_some_and(|(bus, ports)| {
        let number = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        number(bus) && ports.split('.').all(number)
    })
}

/// Where `disk` (`sda`) or its first mounted partition is mounted.
#[cfg(target_os = "linux")]
fn mount_of(disk: &str, mounts: &str) -> Option<PathBuf> {
    mounts.lines().find_map(|l| {
        let mut f = l.split(' ');
        let rest = f.next()?.strip_prefix("/dev/")?.strip_prefix(disk)?;
        rest.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| f.next().map(|p| PathBuf::from(unescape(p))))
            .flatten()
    })
}

/// A path of `/proc/self/mounts`: a space is `\040`.
#[cfg(target_os = "linux")]
fn unescape(s: &str) -> String {
    let mut out = Vec::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let octal = (b[i] == b'\\')
            .then(|| s.get(i + 1..i + 4))
            .flatten()
            .and_then(|o| u8::from_str_radix(o, 8).ok());
        out.push(octal.unwrap_or(b[i]));
        i += if octal.is_some() { 4 } else { 1 };
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// en: Ask udisks to mount the drive `name` (`/dev/sda`) as the desktop would, for this user and
/// with no password; it goes away with the drive. ja: udisks に頼んでマウントする(デスクトップの
/// 自動マウントと同じ。この利用者のもので、パスワードは聞かせない。ドライブが消えれば外れる)。
#[cfg(target_os = "linux")]
pub(crate) fn mount(name: &str) -> Result<(), String> {
    let out = std::process::Command::new("udisksctl")
        .args(["mount", "--no-user-interaction", "-b", name])
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("udisksctl: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    let said = String::from_utf8_lossy(&out.stderr);
    Err(said.lines().next().unwrap_or("udisksctl failed").to_owned())
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn mount(name: &str) -> Result<(), String> {
    Err(format!("{name} is not mounted"))
}

#[cfg(all(test, target_os = "linux"))]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// As read off a XIAO CH32X035's bootloader.
    const INFO: &str = "TinyUF2 Bootloader 0.36.0-34-g4ce8a4d-dirty - tinyusb (0.21.0-599-gea1d867ce)\r\nModel: Seeed Studio XIAO CH32X035\r\nBoard-ID: Seeed-XIAO-CH32X035-v1.0\r\nDate: Dec  9 2026\r\nFlash Size: 0x0000F800 bytes\r\n";

    #[test]
    fn info_fields() {
        let i = Info::parse(INFO);
        assert_eq!(i.model, "Seeed Studio XIAO CH32X035");
        assert_eq!(i.board_id, "Seeed-XIAO-CH32X035-v1.0");
        assert_eq!(i.flash_size, Some(0xf800));
        assert_eq!(Info::parse("nothing here"), Info::default());
    }

    #[test]
    fn positions_and_mounts() {
        assert!(is_usb_position("3-2.4.1"));
        assert!(is_usb_position("1-1"));
        for no in ["3-2.4:1.0", "usb3", "host6", "0000:00:14.0", "3-", "-1"] {
            assert!(!is_usb_position(no), "{no}");
        }
        let mounts = "/dev/sdb2 / ext4 rw 0 0\n/dev/sdaa /mnt/x vfat rw 0 0\n/dev/sda /media/me/MY\\040BOOT vfat rw 0 0\n";
        assert_eq!(
            mount_of("sda", mounts),
            Some(PathBuf::from("/media/me/MY BOOT"))
        );
        assert_eq!(mount_of("sdb", mounts), Some(PathBuf::from("/")));
        assert_eq!(mount_of("sdc", mounts), None);
    }

    #[test]
    fn a_position_only_where_it_is_certain() {
        let xiao = || (Info::parse(INFO), PathBuf::from("E:\\"));
        let other = || (Info::parse("Model: Other Board"), PathBuf::from("F:\\"));
        let usb = |v: &[(&str, &str)]| -> Vec<(String, String)> {
            v.iter().map(|(t, p)| ((*t).into(), (*p).into())).collect()
        };
        let at = |found, usb: &[(String, String)]| -> Vec<Option<String>> {
            placed(found, usb).into_iter().map(|d| d.topology).collect()
        };
        let one = usb(&[("1-2", "XIAO CH32X035"), ("1-3", "USB Stick")]);
        assert_eq!(at(vec![xiao()], &one), [Some("1-2".to_owned())]);
        // The product says nothing, but it is the only drive.
        assert_eq!(at(vec![other()], &one[1..]), [Some("1-3".to_owned())]);
        assert_eq!(at(vec![other()], &one), [None]);
        // Two of a kind; and two drives that would both be the only device.
        let two = usb(&[("1-2", "XIAO CH32X035"), ("1-3", "XIAO CH32X035")]);
        assert_eq!(at(vec![xiao(), xiao()], &two), [None, None]);
        assert_eq!(at(vec![other(), other()], &one[1..]), [None, None]);
    }

    #[test]
    fn the_usb_drives_of_a_machine() {
        let root = std::env::temp_dir().join(format!("ch32rv-uf2-{}", std::process::id()));
        let disk = |at: &str, name: &str, sectors: &str| {
            let d = root.join(at).join(name);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("size"), format!("{sectors}\n")).unwrap();
            std::fs::create_dir_all(d.join("device")).unwrap();
            let model = if at.contains("3-2.4.2") {
                "UF2 Bootloader  \n"
            } else {
                "Stick\n"
            };
            std::fs::write(d.join("device/model"), model).unwrap();
            std::fs::create_dir_all(root.join("block")).unwrap();
            std::os::unix::fs::symlink(&d, root.join("block").join(name)).unwrap();
        };
        let usb = "devices/usb3/3-2/3-2.4";
        disk(&format!("{usb}/3-2.4.1/3-2.4.1:1.0/block"), "sda", "65801");
        disk(&format!("{usb}/3-2.4.2/3-2.4.2:1.0/block"), "sdb", "65801");
        disk(&format!("{usb}/3-2.4.3/3-2.4.3:1.0/block"), "sdc", "65801");
        disk(&format!("{usb}/3-2.4.4/3-2.4.4:1.0/block"), "sdd", "0");
        disk(
            &format!("{usb}/3-2.4.5/3-2.4.5:1.0/block"),
            "sde",
            "250069680",
        );
        disk("devices/ata1", "sdf", "65801");
        let (boot, stick) = (root.join("BOOT DRIVE"), root.join("stick"));
        for d in [&boot, &stick] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(boot.join("INFO_UF2.TXT"), INFO).unwrap();
        let mounts = format!(
            "/dev/sda {} vfat rw 0 0\n/dev/sdc1 {} vfat rw 0 0\n",
            boot.display().to_string().replace(' ', "\\040"),
            stick.display()
        );
        let v = linux_drives(&root.join("block"), &mounts);
        // The bootloader's, and the one not mounted yet; not the user's stick, an empty card
        // reader, a real disk, nor one that is not on USB.
        assert_eq!(
            v.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(),
            ["/dev/sda", "/dev/sdb"]
        );
        assert_eq!(v[0].topology.as_deref(), Some("3-2.4.1"));
        assert_eq!(v[0].root, Some(boot.clone()));
        assert_eq!(v[0].info, Some(Info::parse(INFO)));
        assert_eq!(v[0].takes(), None);
        assert_eq!((v[1].root.clone(), v[1].info.clone()), (None, None));
        assert_eq!((v[0].says_uf2, v[1].says_uf2), (false, true));
        // CURRENT.UF2 says what it takes.
        let image = ch32rv_flash::Image {
            segments: vec![ch32rv_flash::Segment {
                addr: 0x0800_4000,
                data: vec![1; 300],
            }],
        };
        std::fs::write(boot.join("CURRENT.UF2"), image.to_uf2(0x699b_62ec, 0)).unwrap();
        let takes = v[0].takes().unwrap();
        assert_eq!((takes.family, takes.target), (Some(0x699b_62ec), 0x4000));
        std::fs::remove_dir_all(root).unwrap();
    }
}
