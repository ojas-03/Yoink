//! `s3-drag` — spike S3: Windows OLE drag-and-drop experiments for Yoink.
//!
//! Throwaway prototype answering (see README.md for the full matrix):
//!   1. Does an edge strip receive an Explorer drag's data object, and which
//!      formats does a real Explorer drag carry?
//!   2. Does an injected Escape cancel the source drag cleanly?
//!   3. Does a synthetic drag with virtual IStream files drop into Explorer
//!      without freezing it (async via IDataObjectAsyncCapability)?
//!   4. Which targets accept virtual files vs require real paths?
//!   5. Do folders work?
//!
//! Never logs file contents (spec I6). File names only.

mod cancel;
mod common;
mod edge;
mod source;

use std::process::ExitCode;

use windows::Win32::System::Ole::{OleInitialize, OleUninitialize};
use windows_core::Result;

use crate::source::{Plan, Spec};

fn flag(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}

fn opt_usize(args: &[String], name: &str, default: usize) -> usize {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn opt_u64(args: &[String], name: &str, default: u64) -> u64 {
    opt_usize(args, name, default as usize) as u64
}

fn opt_str(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

fn usage() {
    println!(
        "s3-drag — OLE drag-and-drop spike (throwaway)\n\
         \n\
         USAGE:\n\
         \x20 s3-drag edge-strip [--edge right|left] [--width 12] [--mode opaque|transparent] [--seconds N]\n\
         \x20 s3-drag cancel-drag [--countdown 3] [--repeat 1] [--interval-ms 500]\n\
         \x20 s3-drag virtual-drag [--files 3] [--size-kb 1024] [--kbps 1024] [--async|--no-async] [--real]\n\
         \x20 s3-drag folder-drag [--dirs 2] [--files 3] [--size-kb 256] [--kbps 1024] [--async|--no-async] [--real]\n\
         \n\
         edge-strip: thin top-most drop target pinned to a screen edge; logs\n\
         formats + file names of drags that cross it. transparent adds\n\
         WS_EX_TRANSPARENT (click-through); opaque is the fallback.\n\
         \n\
         cancel-drag: injects scan-code Escape after a countdown while you\n\
         hold a real drag; prints whether the press was observed.\n\
         \n\
         virtual-drag / folder-drag: small window; hold LMB inside it and\n\
         drag out, or press 'D' then click the drop target. Offers\n\
         FileGroupDescriptorW + FileContents IStreams throttled to --kbps.\n\
         --real also materialises real files under %TEMP%\\s3-drag-real and\n\
         offers CF_HDROP. --async accepts SetAsyncMode; --no-async refuses."
    );
}

fn virtual_specs(files: usize, size_kb: u64) -> Vec<Spec> {
    let mtime = crate::common::filetime_from_unix(1_750_000_000);
    (0..files)
        .map(|i| Spec {
            rel: format!("yoink-virtual-{i}.bin"),
            is_dir: false,
            size: size_kb * 1024,
            mtime,
        })
        .collect()
}

fn folder_specs(dirs: usize, files: usize, size_kb: u64) -> Vec<Spec> {
    let mtime = crate::common::filetime_from_unix(1_750_000_000);
    let root = "yoink-tree";
    let mut specs = vec![Spec {
        rel: root.to_string(),
        is_dir: true,
        size: 0,
        mtime,
    }];
    for d in 0..dirs {
        specs.push(Spec {
            rel: format!("{root}\\sub-{d}"),
            is_dir: true,
            size: 0,
            mtime,
        });
        for f in 0..files {
            specs.push(Spec {
                rel: format!("{root}\\sub-{d}\\file-{f}.txt"),
                is_dir: false,
                size: size_kb * 1024,
                mtime,
            });
        }
    }
    specs.push(Spec {
        rel: format!("{root}\\readme.txt"),
        is_dir: false,
        size: 64 * 1024,
        mtime,
    });
    specs
}

fn run(args: &[String]) -> Result<()> {
    match args.first().map(String::as_str) {
        Some("edge-strip") => {
            let width = opt_usize(args, "--width", 12) as i32;
            let left = opt_str(args, "--edge").as_deref() == Some("left");
            let transparent = opt_str(args, "--mode").as_deref() == Some("transparent");
            let seconds = opt_str(args, "--seconds").and_then(|v| v.parse::<u64>().ok());
            edge::run(width, left, transparent, seconds)
        }
        Some("cancel-drag") => {
            let countdown = opt_u64(args, "--countdown", 3);
            let repeat = opt_u64(args, "--repeat", 1) as u32;
            let interval = opt_u64(args, "--interval-ms", 500);
            cancel::run(countdown, repeat, interval)
        }
        Some("virtual-drag") | Some("folder-drag") => {
            let is_folder = args[0] == "folder-drag";
            let specs = if is_folder {
                folder_specs(
                    opt_usize(args, "--dirs", 2),
                    opt_usize(args, "--files", 3),
                    opt_u64(args, "--size-kb", 256),
                )
            } else {
                virtual_specs(
                    opt_usize(args, "--files", 3),
                    opt_u64(args, "--size-kb", 1024),
                )
            };
            let real_dir = if flag(args, "--real") {
                Some(std::env::temp_dir().join("s3-drag-real"))
            } else {
                None
            };
            source::run(Plan {
                specs,
                bps: opt_u64(args, "--kbps", 1024) * 1024,
                // default: async allowed; --no-async refuses SetAsyncMode.
                allow_async: !flag(args, "--no-async"),
                real_dir,
                label: if is_folder {
                    "folder-drag"
                } else {
                    "virtual-drag"
                },
            })
        }
        _ => {
            usage();
            Ok(())
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // OleInitialize (not CoInitialize): OLE drag-and-drop requires it, and it
    // puts this thread in an STA.
    // SAFETY: called once on the main thread before any COM use.
    if let Err(e) = unsafe { OleInitialize(None) } {
        eprintln!("OleInitialize failed: {e}");
        return ExitCode::FAILURE;
    }
    let code = match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    };
    // SAFETY: pairs with the OleInitialize above.
    unsafe { OleUninitialize() };
    code
}
