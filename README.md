<div align="center">

<img src=".github/readme/hero.svg" width="100%" alt="Yoink. One mouse and one keyboard for all your Windows PCs. A cursor carries a file from one screen to the next.">

<br><br>

[![Release](https://img.shields.io/github/v/release/ojas-03/Yoink?style=for-the-badge&label=release&color=3567FE&labelColor=0A101C)](https://github.com/ojas-03/Yoink/releases/latest)
[![Downloads](https://img.shields.io/github/downloads/ojas-03/Yoink/total?style=for-the-badge&color=3567FE&labelColor=0A101C)](https://github.com/ojas-03/Yoink/releases)
![Windows 10 and 11](https://img.shields.io/badge/Windows-10%20%7C%2011-3567FE?style=for-the-badge&labelColor=0A101C)
[![License](https://img.shields.io/badge/license-MIT%20%2F%20Apache--2.0-3567FE?style=for-the-badge&labelColor=0A101C)](#license)

### [⬇&nbsp; Download for Windows](https://github.com/ojas-03/Yoink/releases/latest/download/Yoink-Setup.exe)

[What it does](#what-it-does) &nbsp;·&nbsp; [Get started](#get-started) &nbsp;·&nbsp; [Before you install](#before-you-install) &nbsp;·&nbsp; [Shortcuts](#shortcuts) &nbsp;·&nbsp; [Security](#security-and-privacy) &nbsp;·&nbsp; [Help](#help)

</div>

---

Push the mouse over the edge of one screen and it carries on at the next PC. The keyboard goes with it, and so do your clipboard, the files you drag and even open windows. Your PCs talk to each other directly over your own network, with no cloud and no account.

## What it does

<table>
<tr>
<td width="50%" valign="top">
<img src=".github/readme/mouse.svg" width="100%" alt="The mouse crosses to the next PC and the keyboard types there">
<h3>Mouse and keyboard</h3>
Arrange your PCs on screen the way they stand on your desk. The cursor crosses where they touch.
</td>
<td width="50%" valign="top">
<img src=".github/readme/clipboard.svg" width="100%" alt="Text is copied on one PC and pasted on the other">
<h3>Clipboard</h3>
Copy here, paste there: text, pictures, files and folders. Large files are only transferred when you paste them.
</td>
</tr>
<tr>
<td width="50%" valign="top">
<img src=".github/readme/files.svg" width="100%" alt="A file is dragged into a folder on the other PC">
<h3>Files</h3>
Drag a file over the edge into a folder on the other PC, or send it from the app and find it in Downloads.
</td>
<td width="50%" valign="top">
<img src=".github/readme/windows.svg" width="100%" alt="A window moves to the other PC and a small widget stays behind">
<h3>Windows</h3>
Send an open window to another PC and use it there. The program keeps running where it is, so nothing is installed twice.
</td>
</tr>
</table>

<details>
<summary><b>More that it can do</b></summary>
<br>

| | |
|---|---|
| **Up to 5 PCs** | Any of them can leave. The others carry on, and it comes back by itself. |
| **Several screens per PC** | You choose at which screen and on which side the cursor crosses. |
| **Two people on one PC** | Each has a cursor of their own. Whoever sits at the PC always goes first. |
| **Permissions for each PC** | Mouse and keyboard, clipboard, files and windows can each be switched off. |
| **Pause** | One click stops all sharing, and the other PCs show that this one is paused. |
| **Updates** | One button in Settings. An update is only installed if its signature is right. |

</details>

## Get started

1. **Install Yoink on each PC** with [`Yoink-Setup.exe`](https://github.com/ojas-03/Yoink/releases/latest/download/Yoink-Setup.exe).
2. **On one PC**, choose **Start here**. It shows a 6-digit code.
3. **On the others**, choose that PC in the list and type the code. Then choose **Allow** on the first one.
4. **Drag the PCs** into the order they stand in, and push the mouse over the edge.

> [!TIP]
> Lost the cursor? <kbd>Ctrl</kbd> + <kbd>Alt</kbd> + <kbd>Shift</kbd> + <kbd>H</kbd> brings it back to the PC you are sitting at.

## Before you install

> [!WARNING]
> **Windows will probably warn you about an unknown publisher.** Yoink has no paid certificate. Download it only from this page. If you trust it, choose **More info**, then **Run anyway**. Every release has a `SHA256SUMS.txt` to check your download against.

> [!IMPORTANT]
> **Yoink runs with administrator rights.** Windows does not let other programs click or type in the windows of administrators, such as Task Manager. A PC that you let in can use yours as if somebody sat in front of it, so only connect PCs you trust.

> [!NOTE]
> **Your network has to be set to *Private* in Windows**, and all PCs have to be in the same one. Guest Wi-Fi often keeps devices apart.

<details>
<summary><b>What you need</b></summary>
<br>

| | |
|---|---|
| **Windows** | Windows 10 version 2004 or newer, or Windows 11. 64-bit (x64). |
| **Network** | The same local network for all PCs, by cable or Wi-Fi. |
| **Rights** | An administrator has to install it. |

</details>

<details>
<summary><b>What it cannot do</b></summary>
<br>

- **Work over the internet.** It is made for one local network.
- **Answer the lock screen or administrator prompts of another PC.** That has to be done at the PC itself.
- **Show protected videos** in a window on another PC. They stay black.
- **Cross out of a full-screen game or app.** Leave full screen first.
- **Share a PC that you use through Remote Desktop.**
- **Share a very large copy.** Text and pictures can have up to 32 MB. Files have no such limit.
- **Run on macOS or Linux.**

</details>

## Shortcuts

| Keys | What happens |
|---|---|
| <kbd>Ctrl</kbd> + <kbd>Alt</kbd> + <kbd>Shift</kbd> + <kbd>H</kbd> | The mouse and keyboard come back to this PC at once. |
| <kbd>Ctrl</kbd> + <kbd>Alt</kbd> + <kbd>L</kbd> | The cursor stays on this PC. Press it again to let it go. |
| <kbd>Ctrl</kbd> + <kbd>Alt</kbd> + <kbd>W</kbd> | The window in front goes to the other PC. Pressed there, it comes back. |

You can change all three in Settings.

## Security and privacy

```mermaid
flowchart LR
    A["💻 Your PC"] <-->|"encrypted, directly"| B["🖥️ Your other PC"]
    A -.->|"only when you press<br>Check for updates"| G["GitHub"]
```

- **Encrypted.** All traffic between your PCs uses QUIC with TLS 1.3.
- **Nobody gets in by accident.** A new PC needs the 6-digit code, and somebody has to allow it. The code changes after every attempt and every 5 minutes.
- **No account, cloud or telemetry.** Yoink contacts the internet only when you ask it for an update.
- **Never logged:** what you type, what you copy, what is in your files, and pairing codes.

Found a security problem? Please don't describe it in a public issue. [Open an issue](https://github.com/ojas-03/Yoink/issues/new) that only asks for a private contact.

## Help

<details>
<summary><b>The PCs don't find each other</b></summary>
<br>

- Are both in the same network? Guest Wi-Fi often keeps devices apart.
- Is the network **Private**? Look in Windows under **Settings → Network & internet**, in the properties of your network.
- Still nothing? Choose **Add a PC** on the first one. It shows an address that you can type on the other one under **Connect by address**.

</details>

<details>
<summary><b>The cursor doesn't cross</b></summary>
<br>

- Push straight through the edge, away from the corners.
- Is sharing paused on one of them? Is **Other PCs may use this one** on over there?
- Did you press <kbd>Ctrl</kbd> + <kbd>Alt</kbd> + <kbd>L</kbd>? Press it again.
- Is a full-screen app in front? Leave full screen first.
- Choose the other PC on the desk. **Where the cursor crosses** shows which edges belong together.

</details>

<details>
<summary><b>Keys come out wrong on the other PC</b></summary>
<br>

The keyboard layout of the PC you are controlling decides which character appears. Set both PCs to the same layout.

</details>

<details>
<summary><b>A window from another PC stays black</b></summary>
<br>

Protected videos stay black, because Windows gives their picture to no other program. Choose **Send back** in the bar above the window to return it.

</details>

<details>
<summary><b>Something else</b></summary>
<br>

[Open an issue](https://github.com/ojas-03/Yoink/issues/new) and say what you did and what happened. The log of **both** PCs helps most:

```
%LOCALAPPDATA%\Yoink\logs\yoink.log
```

It contains the names and addresses of your PCs, so look through it before you share it.

</details>

## For developers

<details>
<summary><b>Build it yourself</b></summary>
<br>

You need [Rust](https://rustup.rs) and the Visual Studio C++ build tools with the Windows SDK. Rust picks the right version by itself.

```sh
git clone https://github.com/ojas-03/Yoink.git
cd Yoink
cargo build --release -p yoink-app
```

`cargo xtask ci` runs every check that CI runs. It also needs `cargo-deny`.

</details>

<details>
<summary><b>How the code is arranged</b></summary>
<br>

| Crate | What is in it |
|---|---|
| `yoink-app` | The program and its pages, made with GPUI |
| `yoink-ui-model` | What the pages show, without drawing anything |
| `yoink-core` | The engine: rooms, control, clipboard, files and windows |
| `yoink-layout` | Screens, edges and where the cursor crosses |
| `yoink-net`, `yoink-proto` | Connections, pairing and the messages between PCs |
| `yoink-media` | Pictures of windows on their way to another PC |
| `yoink-platform`, `yoink-platform-windows` | Everything that talks to Windows |

</details>

## License

[MIT](LICENSE-MIT) or [Apache 2.0](LICENSE-APACHE), whichever you prefer.
