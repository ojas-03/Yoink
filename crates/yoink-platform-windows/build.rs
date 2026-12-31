//! Compiles what the graphics card does with pictures of windows (`showing/scale.hlsl`),
//! with `fxc.exe` of the Windows SDK, which GPUI needs as well.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::{env, io};

const SOURCE: &str = "src/showing/scale.hlsl";
/// Each part: its name in the source, what kind it is, and the file it becomes.
const PARTS: [(&str, &str, &str); 2] = [
    ("everything", "vs_4_0", "scale.vs"),
    ("pixel", "ps_4_0", "scale.ps"),
];

fn main() -> io::Result<()> {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={SOURCE}");
    let is_windows = env::var("CARGO_CFG_TARGET_OS").is_ok_and(|os| os == "windows");
    let Some(out) = env::var_os("OUT_DIR").filter(|_| is_windows) else {
        return Ok(());
    };
    let fxc = find_fxc().ok_or_else(|| io::Error::other("no fxc.exe in the Windows SDK"))?;
    for (name, kind, file) in PARTS {
        let done = Command::new(&fxc)
            .args(["/nologo", "/O3", "/WX", "/T", kind, "/E", name, "/Fo"])
            .arg(Path::new(&out).join(file))
            .arg(SOURCE)
            .output()?;
        if !done.status.success() {
            let said = String::from_utf8_lossy(&done.stderr).into_owned();
            return Err(io::Error::other(said));
        }
    }
    Ok(())
}

fn find_fxc() -> Option<PathBuf> {
    let sdk = find_msvc_tools::find_windows_sdk(&env::var("CARGO_CFG_TARGET_ARCH").ok()?)?;
    let mut places = sdk.path().map(|folder| folder.join("fxc.exe"));
    places.find(|place| place.is_file())
}
