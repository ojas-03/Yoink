//! `cancel-drag` subcommand: injects a scan-code Escape key press while a real
//! drag is in flight, to answer "does the source drag cancel cleanly?".

use std::thread::sleep;
use std::time::Duration;

use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP,
    KEYEVENTF_SCANCODE, VIRTUAL_KEY, VK_ESCAPE,
};
use windows_core::Result;

/// Scan code for Escape on the standard PC/AT layout.
const SCANCODE_ESCAPE: u16 = 0x01;

fn key_input(scan: u16, key_up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                // With KEYEVENTF_SCANCODE the OS derives the virtual key from
                // the scan code; wVk is ignored.
                wVk: VIRTUAL_KEY(0),
                wScan: scan,
                dwFlags: if key_up {
                    KEYEVENTF_SCANCODE | KEYEVENTF_KEYUP
                } else {
                    KEYEVENTF_SCANCODE
                },
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn inject_escape() -> u32 {
    let inputs = [
        key_input(SCANCODE_ESCAPE, false),
        key_input(SCANCODE_ESCAPE, true),
    ];
    // SAFETY: `inputs` is a valid array of INPUT; size matches the element.
    unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) }
}

pub fn run(countdown_secs: u64, repeat: u32, interval_ms: u64) -> Result<()> {
    println!("Start a real drag NOW (e.g. drag a file from Explorer and hold it).");
    for remaining in (1..=countdown_secs).rev() {
        println!("  injecting Escape in {remaining}s…");
        sleep(Duration::from_secs(1));
    }
    for i in 0..repeat {
        let sent = inject_escape();
        // The low bit of GetAsyncKeyState reports whether the key was pressed
        // since the last call: a cheap way to confirm the injection landed.
        // SAFETY: GetAsyncKeyState has no preconditions.
        let seen = unsafe { GetAsyncKeyState(VK_ESCAPE.0 as i32) };
        println!(
            "  escape #{i}: SendInput -> {sent}/2, GetAsyncKeyState(VK_ESCAPE)=0x{seen:04x} \
             (bit0 set = press observed by the system)"
        );
        if i + 1 < repeat {
            sleep(Duration::from_millis(interval_ms));
        }
    }
    println!("Did the source drag cancel cleanly? Record the observation in the README table.");
    Ok(())
}
