//! The `xtask release` subcommand: builds the statically linked app and
//! packages it with the licenses into `dist/`: an installer, a zip for
//! trying it out, and the program itself for those that update themselves,
//! plus a `SHA256SUMS.txt`.

use std::io::{self, Cursor, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use crate::updates::PUBLIC;

/// The workspace version; xtask inherits it through `version.workspace`.
pub const WORKSPACE_VERSION: &str = env!("CARGO_PKG_VERSION");

/// The app binary as it appears in the build output, in the zip and beside
/// it.
pub const EXE: &str = "yoink-app.exe";
/// License files at the workspace root, shipped next to the binary.
const LICENSES: [&str; 2] = ["LICENSE-APACHE", "LICENSE-MIT"];
/// The installer. It has no version in its name, so that one link always
/// leads to the newest.
pub const SETUP: &str = "Yoink-Setup.exe";
/// What Inno Setup makes it from.
const SCRIPT: &str = "installer/yoink.iss";
/// Its compiler, where Inno Setup puts it. [`ISCC_ENV`] names another one.
const ISCC: &str = r"C:\Program Files (x86)\Inno Setup 6\ISCC.exe";
const ISCC_ENV: &str = "YOINK_ISCC";
/// The sums file written next to them.
pub const SUMS: &str = "SHA256SUMS.txt";
/// Links the MSVC C runtime statically, so the zip runs without the VC++
/// redistributable.
const RUSTFLAGS: &str = "-C target-feature=+crt-static";
const BUILD_ARGS: [&str; 4] = ["build", "--release", "--package", "yoink-app"];
/// The app manifest stamped over the linker-injected one after the build.
/// It must carry every entry gpui's manifest does, plus
/// `requireAdministrator` (UIPI: injected input only reaches elevated
/// windows from an elevated process — owner decision, alpha build 5).
const MANIFEST: &str = "crates/yoink-app/yoink-app.manifest";

/// Why `release` stopped.
#[derive(Debug, thiserror::Error)]
pub enum ReleaseError {
    /// `--version` was missing or malformed.
    #[error("usage: cargo xtask release --version X.Y.Z")]
    Usage,
    /// The requested version is not the one in the root `Cargo.toml`.
    #[error("version {given} does not match the workspace version {workspace}")]
    VersionMismatch {
        /// The version passed on the command line.
        given: String,
        /// The `[workspace.package]` version.
        workspace: &'static str,
    },
    /// The release build could not start or reported failure.
    #[error("release build failed: {0}")]
    Build(String),
    /// `mt.exe` was not found or failed to stamp the manifest.
    #[error("manifest stamping failed: {0}")]
    Manifest(String),
    /// `signtool.exe` was asked for (`YOINK_SIGN_*` set) but missing or
    /// refused the signature.
    #[error("signing failed: {0}")]
    Sign(String),
    /// Inno Setup is missing or refused the script.
    #[error("the installer failed: {0}")]
    Setup(String),
    /// Nobody could ever update it.
    #[error("{0} has no key for updates yet: cargo xtask key")]
    NoKey(String),
    /// Reading an input or writing an output failed.
    #[error("{}: {source}", path.display())]
    Io {
        /// The file or directory involved.
        path: PathBuf,
        /// The underlying error.
        source: io::Error,
    },
    /// The zip writer failed.
    #[error("zip: {0}")]
    Zip(#[from] zip::result::ZipError),
}

/// The root of the repository.
pub fn root() -> &'static Path {
    let xtask = Path::new(env!("CARGO_MANIFEST_DIR"));
    xtask.parent().unwrap_or(Path::new("."))
}

/// Parse `--version X.Y.Z`, build the app and package it into `dist/`.
pub fn run_release(args: impl IntoIterator<Item = String>) -> Result<(), ReleaseError> {
    let version = requested_version(args, WORKSPACE_VERSION)?;
    let root = root();
    needs_key(&version, root)?;
    println!(
        "=== build: RUSTFLAGS=\"{RUSTFLAGS}\" cargo {}",
        BUILD_ARGS.join(" ")
    );
    if std::env::var_os(crate::ci::DRY_RUN_ENV).is_some_and(|v| v == "1") {
        return Ok(());
    }
    let status = Command::new("cargo")
        .args(BUILD_ARGS)
        .current_dir(root)
        .env("RUSTFLAGS", RUSTFLAGS)
        .status()
        .map_err(|e| ReleaseError::Build(e.to_string()))?;
    check_status(status)?;
    let target =
        std::env::var_os("CARGO_TARGET_DIR").map_or_else(|| root.join("target"), PathBuf::from);
    let exe = target.join("release").join(EXE);
    stamp_manifest(&exe, root)?;
    sign_exe(&exe)?;
    let dist = root.join("dist");
    let zip = package(&version, &exe, root, &dist)?;
    let setup = make_setup(&version, &exe, root, &dist)?;
    sign_exe(&setup)?;
    let program = dist.join(EXE);
    std::fs::copy(&exe, &program).map_err(io_at(&program))?;
    write_sums(&dist, &[&setup, &zip, &program])?;
    println!(
        "=== wrote {}, {} and {SUMS}",
        setup.display(),
        zip.display()
    );
    Ok(())
}

/// A version for everybody has the key for its updates. One with a word such
/// as "alpha" may do without.
fn needs_key(version: &str, root: &Path) -> Result<(), ReleaseError> {
    let key = std::fs::read_to_string(root.join(PUBLIC));
    let has_key = key.is_ok_and(|key| !key.trim().is_empty());
    if has_key || version.contains('-') {
        Ok(())
    } else {
        Err(ReleaseError::NoKey(version.to_owned()))
    }
}

/// Lets Inno Setup make the installer for `exe`, and returns its path.
fn make_setup(version: &str, exe: &Path, root: &Path, out: &Path) -> Result<PathBuf, ReleaseError> {
    let compiler = std::env::var_os(ISCC_ENV).map_or_else(|| PathBuf::from(ISCC), PathBuf::from);
    println!("=== installer: {} {SCRIPT}", compiler.display());
    let status = Command::new(&compiler)
        .arg("/Qp")
        .arg(format!("/DVersion={version}"))
        .arg(format!("/DNumbers={}", numbers(version)))
        .arg(format!("/DExe={}", exe.display()))
        .arg(format!("/O{}", out.display()))
        .arg(root.join(SCRIPT))
        .status()
        .map_err(|e| ReleaseError::Setup(format!("{} ({e})", compiler.display())))?;
    if !status.success() {
        return Err(ReleaseError::Setup(status.to_string()));
    }
    Ok(out.join(SETUP))
}

/// The four numbers that Windows wants of a version, without a word such as
/// "alpha".
fn numbers(version: &str) -> String {
    let plain = version.split('-').next().unwrap_or_default();
    format!("{plain}.0")
}

/// Replaces the exe's embedded manifest with [`MANIFEST`] via `mt.exe`,
/// then verifies the elevated execution level landed. The linker's own
/// manifest (gpui's `windows-manifest` feature) stays asInvoker, so
/// shipping without this stamp silently loses UIPI coverage.
fn stamp_manifest(exe: &Path, root: &Path) -> Result<(), ReleaseError> {
    let mt = find_mt().ok_or_else(|| {
        ReleaseError::Manifest("mt.exe not found (install a Windows SDK)".to_string())
    })?;
    println!("=== manifest: {} {}", mt.display(), MANIFEST);
    let status = Command::new(&mt)
        .arg("-nologo")
        .arg("-manifest")
        .arg(root.join(MANIFEST))
        .arg(format!("-outputresource:{};#1", exe.display()))
        .status()
        .map_err(|e| ReleaseError::Manifest(e.to_string()))?;
    if !status.success() {
        return Err(ReleaseError::Manifest(status.to_string()));
    }
    let bytes = std::fs::read(exe).map_err(io_at(exe))?;
    if !bytes
        .windows(b"requireAdministrator".len())
        .any(|w| w == b"requireAdministrator")
    {
        return Err(ReleaseError::Manifest(
            "stamped exe lacks requireAdministrator".to_string(),
        ));
    }
    Ok(())
}

/// Signs the exe when the owner points at a certificate —
/// `YOINK_SIGN_CERT` (a thumbprint in the current user's cert store) or
/// `YOINK_SIGN_PFX` (a `.pfx` path, `YOINK_SIGN_PASSWORD` if it needs
/// one). Unsigned builds are the default: a self-signed exe gains no
/// SmartScreen trust, so signing is opt-in until a real code-signing
/// certificate exists. The timestamp counter-signature keeps the
/// signature valid past the certificate's own expiry.
fn sign_exe(exe: &Path) -> Result<(), ReleaseError> {
    let cert = std::env::var_os("YOINK_SIGN_CERT");
    let pfx = std::env::var_os("YOINK_SIGN_PFX");
    if cert.is_none() && pfx.is_none() {
        return Ok(());
    }
    let tool = find_sdk_tool("signtool.exe").ok_or_else(|| {
        ReleaseError::Sign("signtool.exe not found (install a Windows SDK)".to_string())
    })?;
    let mut cmd = Command::new(&tool);
    cmd.arg("sign")
        .arg("/fd")
        .arg("SHA256")
        .arg("/tr")
        .arg("http://timestamp.digicert.com")
        .arg("/td")
        .arg("SHA256");
    if let Some(thumbprint) = cert {
        cmd.arg("/sha1").arg(thumbprint);
    }
    if let Some(path) = pfx {
        cmd.arg("/f").arg(path);
        if let Ok(password) = std::env::var("YOINK_SIGN_PASSWORD") {
            cmd.arg("/p").arg(password);
        }
    }
    println!("=== sign: {}", tool.display());
    let status = cmd
        .arg(exe)
        .status()
        .map_err(|e| ReleaseError::Sign(e.to_string()))?;
    if !status.success() {
        return Err(ReleaseError::Sign(status.to_string()));
    }
    Ok(())
}

/// Finds `mt.exe`: on `PATH` first, then the newest Windows SDK under
/// `Program Files (x86)/Windows Kits/10/bin/<ver>/x64/`.
fn find_mt() -> Option<PathBuf> {
    find_sdk_tool("mt.exe")
}

/// Finds an SDK tool (`mt.exe`, `signtool.exe`): on `PATH` first, then
/// the newest Windows SDK under `Program Files (x86)/Windows
/// Kits/10/bin/<ver>/x64/`.
fn find_sdk_tool(name: &str) -> Option<PathBuf> {
    if Command::new(name)
        .arg("/?")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        return Some(PathBuf::from(name));
    }
    let kits = PathBuf::from(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let mut hits: Vec<PathBuf> = std::fs::read_dir(&kits)
        .ok()?
        .flatten()
        .map(|e| e.path().join("x64").join(name))
        .filter(|p| p.exists())
        .collect();
    hits.sort_unstable_by_key(|a| std::cmp::Reverse(sdk_key(a)));
    hits.into_iter().next()
}

/// Sort key for an SDK path: the `10.0.x.y` components of its grandparent
/// dir, highest first.
fn sdk_key(path: &Path) -> [u64; 4] {
    let mut key = [0u64; 4];
    if let Some(name) = path
        .parent()
        .and_then(Path::parent)
        .and_then(Path::file_name)
        .and_then(|n| n.to_str())
    {
        for (slot, part) in key.iter_mut().zip(name.split('.')) {
            *slot = part.parse().unwrap_or(0);
        }
    }
    key
}

fn check_status(status: ExitStatus) -> Result<(), ReleaseError> {
    if status.success() {
        Ok(())
    } else {
        Err(ReleaseError::Build(status.to_string()))
    }
}

/// The value of `--version`, which must equal `workspace`.
fn requested_version(
    args: impl IntoIterator<Item = String>,
    workspace: &'static str,
) -> Result<String, ReleaseError> {
    let mut args = args.into_iter();
    let given = match (args.next().as_deref(), args.next(), args.next()) {
        (Some("--version"), Some(v), None) => v,
        _ => return Err(ReleaseError::Usage),
    };
    if given == workspace {
        Ok(given)
    } else {
        Err(ReleaseError::VersionMismatch { given, workspace })
    }
}

/// The zip's file name for `version`.
pub fn zip_name(version: &str) -> String {
    format!("yoink-{version}-windows-x64.zip")
}

/// Zip `exe` with the license files under `root` into `out`. Returns the
/// zip's path.
pub fn package(
    version: &str,
    exe: &Path,
    root: &Path,
    out: &Path,
) -> Result<PathBuf, ReleaseError> {
    let mut files = vec![(EXE, exe.to_path_buf())];
    files.extend(LICENSES.map(|name| (name, root.join(name))));
    let bytes = zip_files(&files)?;
    let name = zip_name(version);
    let zip = out.join(&name);
    std::fs::create_dir_all(out).map_err(io_at(out))?;
    std::fs::write(&zip, &bytes).map_err(io_at(&zip))?;
    Ok(zip)
}

/// Writes the sums of `files` beside them.
fn write_sums(out: &Path, files: &[&Path]) -> Result<(), ReleaseError> {
    let mut lines = String::new();
    for file in files {
        let bytes = std::fs::read(file).map_err(io_at(file))?;
        let name = file.file_name().unwrap_or_default();
        lines += &sums_line(&bytes, &name.to_string_lossy());
    }
    let sums = out.join(SUMS);
    std::fs::write(&sums, lines).map_err(io_at(&sums))
}

fn io_at(path: &Path) -> impl FnOnce(io::Error) -> ReleaseError + '_ {
    move |source| ReleaseError::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// A deflated zip of `files`, each stored flat under its archive name.
/// Timestamps are the zip epoch, so equal inputs give equal bytes.
fn zip_files(files: &[(&str, PathBuf)]) -> Result<Vec<u8>, ReleaseError> {
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, path) in files {
        let data = std::fs::read(path).map_err(io_at(path))?;
        zip.start_file(*name, options)?;
        zip.write_all(&data).map_err(io_at(path))?;
    }
    Ok(zip.finish()?.into_inner())
}

/// One line in `sha256sum` format: lowercase hex, two spaces, file name.
pub fn sums_line(bytes: &[u8], name: &str) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
    let hex: String = digest.as_ref().iter().map(|b| format!("{b:02x}")).collect();
    format!("{hex}  {name}\n")
}

#[cfg(test)]
mod tests {
    // The workspace denies panic/unwrap/expect in production code; test
    // modules opt back in per spec 4.1.
    #![allow(clippy::panic, clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    /// A fresh fixture dir holding a fake exe and both license files.
    fn fixture(test: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("yoink-xtask-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(EXE), b"MZ fake exe").unwrap();
        for name in LICENSES {
            std::fs::write(dir.join(name), format!("{name} text")).unwrap();
        }
        dir
    }

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn zip_contains_exe_and_licenses() {
        let dir = fixture("zip");
        let zip = package("1.2.3", &dir.join(EXE), &dir, &dir.join("dist")).unwrap();
        assert_eq!(zip, dir.join("dist").join("yoink-1.2.3-windows-x64.zip"));
        let mut archive = zip::ZipArchive::new(std::fs::File::open(&zip).unwrap()).unwrap();
        let mut names: Vec<String> = archive
            .file_names()
            .map(|n| n.unwrap().into_owned())
            .collect();
        names.sort_unstable();
        assert_eq!(names, ["LICENSE-APACHE", "LICENSE-MIT", EXE]);
        let mut exe = Vec::new();
        io::copy(&mut archive.by_name(EXE).unwrap(), &mut exe).unwrap();
        assert_eq!(exe, b"MZ fake exe");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn sums_file_matches_what_is_beside_it() {
        let dir = fixture("sums");
        let dist = dir.join("dist");
        let zip = package("1.2.3", &dir.join(EXE), &dir, &dist).unwrap();
        let setup = dist.join(SETUP);
        std::fs::write(&setup, b"MZ fake setup").unwrap();
        write_sums(&dist, &[&setup, &zip]).unwrap();
        let sums = std::fs::read_to_string(dist.join(SUMS)).unwrap();
        let (first, sums) = sums.split_once('\n').unwrap();
        assert_eq!(
            format!("{first}\n"),
            sums_line(b"MZ fake setup", "Yoink-Setup.exe")
        );
        let (hex, name) = sums.strip_suffix('\n').unwrap().split_once("  ").unwrap();
        assert_eq!(name, "yoink-1.2.3-windows-x64.zip");
        assert_eq!(hex.len(), 64);
        assert!(
            hex.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        );
        assert_eq!(sums, sums_line(&std::fs::read(zip).unwrap(), name));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn sums_line_uses_sha256sum_format() {
        assert_eq!(
            sums_line(b"abc", "f.zip"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad  f.zip\n"
        );
    }

    #[test]
    fn no_version_for_everybody_goes_out_without_a_key() {
        let dir = fixture("nokey");
        assert!(needs_key("1.0.0-alpha.1", &dir).is_ok());
        assert!(matches!(
            needs_key("1.0.0", &dir),
            Err(ReleaseError::NoKey(_))
        ));
        let key = dir.join(PUBLIC);
        std::fs::create_dir_all(key.parent().unwrap()).unwrap();
        std::fs::write(key, "the key").unwrap();
        assert!(needs_key("1.0.0", &dir).is_ok());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Windows shows them in the properties of the installer.
    #[test]
    fn a_version_becomes_four_numbers() {
        assert_eq!(numbers("1.2.3"), "1.2.3.0");
        assert_eq!(numbers("0.4.0-alpha.1"), "0.4.0.0");
    }

    #[test]
    fn version_mismatch_is_refused() {
        match requested_version(args(&["--version", "9.9.9"]), "0.1.0") {
            Err(ReleaseError::VersionMismatch { given, workspace }) => {
                assert_eq!((given.as_str(), workspace), ("9.9.9", "0.1.0"));
            }
            other => panic!("expected a version mismatch, got {other:?}"),
        }
        assert!(matches!(
            requested_version(args(&["--version", "v0.1.0"]), "0.1.0"),
            Err(ReleaseError::VersionMismatch { .. })
        ));
        assert_eq!(
            requested_version(args(&["--version", "0.1.0"]), "0.1.0").unwrap(),
            "0.1.0"
        );
    }

    #[test]
    fn missing_version_is_a_usage_error() {
        for bad in [
            &[][..],
            &["--version"],
            &["0.1.0"],
            &["--version", "0.1.0", "x"],
        ] {
            assert!(matches!(
                requested_version(args(bad), "0.1.0"),
                Err(ReleaseError::Usage)
            ));
        }
    }

    #[test]
    fn missing_license_fails_without_writing() {
        let dir = fixture("nolicense");
        std::fs::remove_file(dir.join("LICENSE-MIT")).unwrap();
        let out = dir.join("dist");
        assert!(matches!(
            package("1.2.3", &dir.join(EXE), &dir, &out),
            Err(ReleaseError::Io { .. })
        ));
        assert!(!out.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
