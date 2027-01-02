//! What Windows shows about Yoink in its list of installed apps.

use windows::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_SET_VALUE, KEY_WOW64_64KEY, REG_SZ, RegCloseKey, RegOpenKeyExW,
    RegSetValueExW,
};
use windows::Win32::UI::Shell::{SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify};
use windows::core::{PCWSTR, Result, w};

/// The entry that the installer makes (`installer/yoink.iss`).
const ENTRY: PCWSTR = w!(
    r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\{B1C1A5E2-6C0D-4C55-9A0F-6B1D0E7F42A7}_is1"
);

/// Says there which version it is, after an update without the installer. `false` if there
/// is no such entry, as for a copy that is not installed.
pub fn show_version(version: &str) -> bool {
    write(HKEY_LOCAL_MACHINE, ENTRY, version).is_ok()
}

/// The program has another icon now. Windows keeps those it has seen, and looks again only
/// when somebody says so: an installer does, and an update without one has to as well.
pub fn show_icon() {
    // SAFETY: nothing is handed over.
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) };
}

fn write(root: HKEY, entry: PCWSTR, version: &str) -> Result<()> {
    let text: Vec<u8> = version
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect();
    let mut key = HKEY::default();
    // SAFETY: live names, a live text that says its size, and a key that is closed here.
    unsafe {
        let rights = KEY_SET_VALUE | KEY_WOW64_64KEY;
        RegOpenKeyExW(root, entry, None, rights, &mut key).ok()?;
        let done = RegSetValueExW(key, w!("DisplayVersion"), None, REG_SZ, Some(&text));
        let _ = RegCloseKey(key);
        done.ok()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use windows::Win32::System::Registry::{
        HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegCreateKeyW, RegDeleteKeyW, RegGetValueW,
    };
    use windows::core::HSTRING;

    use super::*;

    #[test]
    fn the_version_is_changed_where_there_is_an_entry() {
        let name = format!(r"Software\Yoink-Test-{}", std::process::id());
        let name = HSTRING::from(name);
        let (user, entry) = (HKEY_CURRENT_USER, PCWSTR(name.as_ptr()));
        assert!(write(user, entry, "1.2.3").is_err());
        let (mut key, mut text, mut bytes) = (HKEY::default(), [0u16; 32], 64);
        // SAFETY: a key of our own, and a live buffer that says its size.
        unsafe {
            RegCreateKeyW(user, entry, &mut key).ok().unwrap();
            let _ = RegCloseKey(key);
            let done = write(user, entry, "1.2.3-alpha.4");
            let (what, to) = (w!("DisplayVersion"), Some(text.as_mut_ptr().cast()));
            let kind = RRF_RT_REG_SZ;
            let read = RegGetValueW(user, entry, what, kind, None, to, Some(&mut bytes));
            let _ = RegDeleteKeyW(user, entry);
            done.unwrap();
            read.ok().unwrap();
        }
        let length = bytes as usize / 2 - 1;
        assert_eq!(String::from_utf16_lossy(&text[..length]), "1.2.3-alpha.4");
    }
}
