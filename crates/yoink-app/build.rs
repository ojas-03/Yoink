//! Puts Yoink's icon and its name and version into the program, as Windows wants them:
//! the icon for windows, taskbar and tray, the name for the Task Manager and the
//! question for administrator rights. A few hundred bytes in a simple format, so no
//! crate is needed for it.

use std::path::Path;
use std::{env, fs, io};

const ICON: &str = "assets/yoink.ico";
const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;
const RT_VERSION: u16 = 16;
/// GPUI looks for the icon of its windows under this number.
const ICON_ID: u16 = 1;
/// English (United States).
const LANGUAGE: u16 = 0x0409;
const UNICODE: u16 = 1200;

fn main() -> io::Result<()> {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={ICON}");
    let is_msvc = env::var("CARGO_CFG_TARGET_ENV").is_ok_and(|env| env == "msvc");
    let Some(out) = env::var_os("OUT_DIR").filter(|_| is_msvc) else {
        return Ok(());
    };
    // The file begins with an empty resource.
    let mut all = Vec::new();
    add(&mut all, 0, 0, &[]);
    add_icon(&mut all, &fs::read(ICON)?)?;
    let version = env::var("CARGO_PKG_VERSION").unwrap_or_default();
    add(&mut all, RT_VERSION, 1, &version_info(&version));
    let path = Path::new(&out).join("yoink.res");
    fs::write(&path, all)?;
    println!("cargo:rustc-link-arg-bins={}", path.display());
    Ok(())
}

/// Adds a resource. All that is not a number is empty.
fn add(all: &mut Vec<u8>, kind: u16, id: u16, data: &[u8]) {
    let language = if kind == 0 { 0 } else { LANGUAGE };
    for size in [data.len() as u32, 32] {
        all.extend(size.to_le_bytes());
    }
    for half in [0xFFFF, kind, 0xFFFF, id, 0, 0, 0x1030, language, 0, 0, 0, 0] {
        all.extend(half.to_le_bytes());
    }
    all.extend(data);
    pad(all);
}

fn pad(data: &mut Vec<u8>) {
    data.resize(data.len().next_multiple_of(4), 0);
}

/// An icon file is a list of pictures. As resources each of them has a number, and the
/// list names those instead of the places in the file.
fn add_icon(all: &mut Vec<u8>, file: &[u8]) -> io::Result<()> {
    let broken = || io::Error::new(io::ErrorKind::InvalidData, "the icon is broken");
    let count = file.get(4).copied().ok_or_else(broken)?;
    let mut list = file.get(..6).ok_or_else(broken)?.to_vec();
    for n in 0..usize::from(count) {
        let entry = file.get(6 + n * 16..).and_then(|rest| rest.get(..16));
        let entry = entry.ok_or_else(broken)?;
        let number = |at: usize| {
            let bytes = [entry[at], entry[at + 1], entry[at + 2], entry[at + 3]];
            u32::from_le_bytes(bytes) as usize
        };
        let picture = file.get(number(12)..).and_then(|p| p.get(..number(8)));
        let id = n as u16 + 1;
        add(all, RT_ICON, id, picture.ok_or_else(broken)?);
        list.extend(&entry[..12]);
        list.extend(id.to_le_bytes());
    }
    add(all, RT_GROUP_ICON, ICON_ID, &list);
    Ok(())
}

/// `VS_VERSIONINFO`: numbers, and then texts for people.
fn version_info(version: &str) -> Vec<u8> {
    let mut numbers = version.split(['.', '-']).map(|n| n.parse::<u16>());
    let [major, minor, patch] = [(); 3].map(|()| numbers.next().and_then(Result::ok).unwrap_or(0));
    let (high, low) = (
        u32::from(major) << 16 | u32::from(minor),
        u32::from(patch) << 16,
    );
    // Signature, structure version, file and product version, mask, flags, Windows NT, a
    // program, nothing more.
    let fixed = [
        0xFEEF_04BD,
        0x1_0000,
        high,
        low,
        high,
        low,
        0x3F,
        0,
        0x4_0004,
        1,
        0,
        0,
        0,
    ];
    let fixed: Vec<u8> = fixed.into_iter().flat_map(u32::to_le_bytes).collect();
    let texts = [
        ("CompanyName", "Yoink"),
        ("FileDescription", "Yoink"),
        ("FileVersion", version),
        ("InternalName", "yoink-app"),
        ("OriginalFilename", "yoink-app.exe"),
        ("ProductName", "Yoink"),
        ("ProductVersion", version),
    ];
    let texts = texts.map(|(name, text)| {
        let text = utf16(text);
        block(name, 1, (text.len() / 2) as u16, &text, &[])
    });
    let table = block(&format!("{LANGUAGE:04x}{UNICODE:04x}"), 1, 0, &[], &texts);
    let texts = block("StringFileInfo", 1, 0, &[], &[table]);
    let language: Vec<u8> = [LANGUAGE, UNICODE]
        .into_iter()
        .flat_map(u16::to_le_bytes)
        .collect();
    let language = block("Translation", 0, 4, &language, &[]);
    let language = block("VarFileInfo", 1, 0, &[], &[language]);
    block(
        "VS_VERSION_INFO",
        0,
        fixed.len() as u16,
        &fixed,
        &[texts, language],
    )
}

fn utf16(text: &str) -> Vec<u8> {
    let units = text.encode_utf16().chain([0]);
    units.flat_map(u16::to_le_bytes).collect()
}

/// Its length, that of its value and whether that is text; its name; the value; and
/// what is in it, each from a multiple of four on.
fn block(name: &str, text: u16, length: u16, value: &[u8], inside: &[Vec<u8>]) -> Vec<u8> {
    let mut all = vec![0; 2];
    all.extend(length.to_le_bytes());
    all.extend(text.to_le_bytes());
    all.extend(utf16(name));
    pad(&mut all);
    all.extend(value);
    for part in inside {
        pad(&mut all);
        all.extend(part);
    }
    let length = all.len() as u16;
    all[..2].copy_from_slice(&length.to_le_bytes());
    all
}
