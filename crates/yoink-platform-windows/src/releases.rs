//! The files of a release from GitHub, by Windows' own HTTP client: it knows the proxies
//! of this PC and whom it trusts.

use std::ffi::c_void;
use std::ops::ControlFlow;
use std::ptr;

use windows::Win32::Networking::WinHttp::{
    URL_COMPONENTS, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_SECURE,
    WINHTTP_INTERNET_SCHEME_HTTPS, WINHTTP_OPEN_REQUEST_FLAGS, WINHTTP_QUERY_CONTENT_LENGTH,
    WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_FLAG_NUMBER64, WINHTTP_QUERY_STATUS_CODE,
    WinHttpCloseHandle, WinHttpConnect, WinHttpCrackUrl, WinHttpOpen, WinHttpOpenRequest,
    WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest,
    WinHttpSetTimeouts,
};
use windows::core::{Error, HSTRING, PCWSTR, Result, w};
use yoink_platform::{GetError, Releases};

/// Where Yoink's releases are.
const YOINK: &str = "https://github.com/ojas-03/Yoink";
/// How long finding, reaching, asking and answering may take, each, in milliseconds.
const PATIENCE_MS: i32 = 15_000;
/// How much is read at once.
const PIECE: usize = 64 << 10;
const FOUND: u32 = 200;
const NOT_FOUND: u32 = 404;

/// The Win32 [`Releases`].
#[derive(Debug, Clone)]
pub struct GitHubReleases {
    repository: String,
}

impl Default for GitHubReleases {
    fn default() -> Self {
        Self::of(YOINK)
    }
}

impl GitHubReleases {
    /// Those of another repository, or of a server that looks like one.
    pub fn of(repository: impl Into<String>) -> Self {
        let repository = repository.into();
        Self { repository }
    }
}

impl Releases for GitHubReleases {
    fn get(
        &self,
        of: Option<&str>,
        name: &str,
        limit: u64,
        progress: &mut dyn FnMut(u64, Option<u64>) -> ControlFlow<()>,
    ) -> std::result::Result<Vec<u8>, GetError> {
        let release = match of {
            Some(version) => format!("download/v{version}"),
            None => "latest/download".to_owned(),
        };
        let url = format!("{}/releases/{release}/{name}", self.repository);
        let got = get(&url, limit, progress).unwrap_or_else(|error| {
            tracing::info!(%error, "no answer about new versions");
            Err(GetError::Unreachable)
        });
        if let Err(why) = &got {
            tracing::info!(name, ?why, "a file of a release is not to be had");
        }
        got
    }
}

/// A handle of WinHTTP.
struct Handle(*mut c_void);

impl Handle {
    fn new(raw: *mut c_void) -> Result<Self> {
        if raw.is_null() {
            Err(Error::from_thread())
        } else {
            Ok(Self(raw))
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: ours, and closed only here.
        let _ = unsafe { WinHttpCloseHandle(self.0) };
    }
}

/// The parts of an address: whether it is a safe one, the server, its port, and the rest.
fn parts(url: &str) -> Result<(bool, HSTRING, u16, HSTRING)> {
    let text: Vec<u16> = url.encode_utf16().collect();
    let mut about = URL_COMPONENTS {
        dwStructSize: size_of::<URL_COMPONENTS>() as u32,
        // Asks for a pointer into `text` instead of a copy.
        dwHostNameLength: u32::MAX,
        dwUrlPathLength: u32::MAX,
        ..Default::default()
    };
    // SAFETY: a live text, and a structure that says its size. The pointers it gets lead
    // into the text, with the lengths beside them.
    unsafe {
        WinHttpCrackUrl(&text, 0, &mut about)?;
        let part = |at: windows::core::PWSTR, length: u32| {
            HSTRING::from_wide(std::slice::from_raw_parts(at.0, length as usize))
        };
        let host = part(about.lpszHostName, about.dwHostNameLength);
        let path = part(about.lpszUrlPath, about.dwUrlPathLength);
        let safe = about.nScheme == WINHTTP_INTERNET_SCHEME_HTTPS;
        Ok((safe, host, about.nPort, path))
    }
}

/// What is at `url`. The outer error is that of a call: nobody is there, or no longer.
fn get(
    url: &str,
    limit: u64,
    progress: &mut dyn FnMut(u64, Option<u64>) -> ControlFlow<()>,
) -> Result<std::result::Result<Vec<u8>, GetError>> {
    let (safe, host, port, path) = parts(url)?;
    // SAFETY: live texts and buffers that say their sizes. Each handle lives longer than
    // those that were made from it. WinHTTP follows no redirection from a safe address to
    // one that is not.
    unsafe {
        let none = PCWSTR::null();
        let proxy = WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY;
        let session = Handle::new(WinHttpOpen(w!("Yoink"), proxy, none, none, 0))?;
        let ms = PATIENCE_MS;
        WinHttpSetTimeouts(session.0, ms, ms, ms, ms)?;
        let server = Handle::new(WinHttpConnect(session.0, &host, port, 0))?;
        let how = if safe {
            WINHTTP_FLAG_SECURE
        } else {
            WINHTTP_OPEN_REQUEST_FLAGS::default()
        };
        let asked = WinHttpOpenRequest(server.0, w!("GET"), &path, none, none, ptr::null(), how);
        let asked = Handle::new(asked)?;
        WinHttpSendRequest(asked.0, None, None, 0, 0, 0)?;
        WinHttpReceiveResponse(asked.0, ptr::null_mut())?;
        match number(&asked, WINHTTP_QUERY_STATUS_CODE).unwrap_or(0) as u32 {
            FOUND => {}
            NOT_FOUND => return Ok(Err(GetError::Missing)),
            _ => return Ok(Err(GetError::Unreachable)),
        }
        let all = number(&asked, WINHTTP_QUERY_CONTENT_LENGTH);
        if all.is_some_and(|all| all > limit) {
            return Ok(Err(GetError::TooLarge));
        }
        let (mut file, mut piece) = (Vec::new(), vec![0u8; PIECE]);
        loop {
            let mut got = 0;
            let (to, room) = (piece.as_mut_ptr().cast(), PIECE as u32);
            WinHttpReadData(asked.0, to, room, &mut got)?;
            if got == 0 {
                break;
            }
            file.extend_from_slice(piece.get(..got as usize).unwrap_or_default());
            if file.len() as u64 > limit {
                return Ok(Err(GetError::TooLarge));
            }
            if progress(file.len() as u64, all).is_break() {
                return Ok(Err(GetError::Unreachable));
            }
        }
        // Whoever hangs up in the middle has not said all.
        let whole = all.is_none_or(|all| all == file.len() as u64);
        Ok(whole.then_some(file).ok_or(GetError::Unreachable))
    }
}

/// A number in the head of the answer.
fn number(asked: &Handle, what: u32) -> Option<u64> {
    let wide = what == WINHTTP_QUERY_CONTENT_LENGTH;
    let form = if wide {
        WINHTTP_QUERY_FLAG_NUMBER64
    } else {
        WINHTTP_QUERY_FLAG_NUMBER
    };
    let (mut value, mut bytes) = (0u64, if wide { 8 } else { 4 });
    let to = Some((&raw mut value).cast());
    let mut index = 0;
    // SAFETY: a live variable that has room for either kind. On this kind of processor
    // the smaller one fills its lower half.
    let got = unsafe {
        WinHttpQueryHeaders(
            asked.0,
            what | form,
            PCWSTR::null(),
            to,
            &mut bytes,
            &mut index,
        )
    };
    got.is_ok().then_some(value)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use std::io::{BufRead as _, BufReader, Write as _};
    use std::net::TcpListener;
    use std::thread::JoinHandle;

    use super::*;

    /// A server that gives these answers one after the other; what it was asked for.
    fn server(answers: Vec<Vec<u8>>) -> (GitHubReleases, JoinHandle<Vec<String>>) {
        let door = TcpListener::bind("127.0.0.1:0").unwrap();
        let at = format!("http://{}/me/it", door.local_addr().unwrap());
        let heard = std::thread::spawn(move || {
            let answer = |answer: Vec<u8>| {
                let (mut caller, _) = door.accept().unwrap();
                let mut lines = BufReader::new(caller.try_clone().unwrap()).lines();
                let first = lines.next().unwrap().unwrap();
                while !lines.next().unwrap().unwrap().is_empty() {}
                caller.write_all(&answer).unwrap();
                first
            };
            answers.into_iter().map(answer).collect()
        });
        (GitHubReleases::of(at), heard)
    }

    fn answer(head: &str, body: &[u8]) -> Vec<u8> {
        let head = format!("HTTP/1.1 {head}\r\nConnection: close\r\n\r\n");
        [head.as_bytes(), body].concat()
    }

    #[test]
    fn a_file_comes_as_it_is() {
        let file: Vec<u8> = (0..300_000u32).map(|n| (n % 251) as u8).collect();
        let head = format!("200 OK\r\nContent-Length: {}", file.len());
        let moved = answer("302 Found\r\nLocation: /elsewhere/x.exe", b"");
        let (releases, heard) = server(vec![moved, answer(&head, &file), answer(&head, &file)]);
        let mut steps = Vec::new();
        let mut hear = |done, all| {
            steps.push((done, all));
            ControlFlow::Continue(())
        };
        let got = releases.get(None, "x.exe", 1 << 20, &mut hear);
        assert_eq!(got.as_ref(), Ok(&file));
        let all = file.len() as u64;
        assert_eq!(steps.last(), Some(&(all, Some(all))));
        assert!(steps.len() > 1 && steps.is_sorted());
        let got = releases.get(Some("1.2.3"), "x.exe", 1 << 20, &mut |_, _| {
            ControlFlow::Continue(())
        });
        assert_eq!(got, Ok(file));
        let heard = heard.join().unwrap();
        let wanted = [
            "GET /me/it/releases/latest/download/x.exe HTTP/1.1",
            "GET /elsewhere/x.exe HTTP/1.1",
            "GET /me/it/releases/download/v1.2.3/x.exe HTTP/1.1",
        ];
        assert_eq!(heard, wanted);
    }

    #[test]
    fn what_goes_wrong_is_told_apart() {
        let large = answer("200 OK\r\nContent-Length: 5000", b"");
        let endless = answer("200 OK", &[7; 5000]);
        let half = answer("200 OK\r\nContent-Length: 900", &[7; 400]);
        let answers = vec![
            answer("404 Not Found\r\nContent-Length: 0", b""),
            answer("503 Busy\r\nContent-Length: 0", b""),
            large,
            endless,
            half,
        ];
        let (releases, heard) = server(answers);
        let get = || releases.get(None, "x", 1_000, &mut |_, _| ControlFlow::Continue(()));
        assert_eq!(get(), Err(GetError::Missing));
        assert_eq!(get(), Err(GetError::Unreachable));
        assert_eq!(get(), Err(GetError::TooLarge));
        assert_eq!(get(), Err(GetError::TooLarge));
        assert_eq!(get(), Err(GetError::Unreachable));
        heard.join().unwrap();
        // By now nobody is there any more.
        assert_eq!(get(), Err(GetError::Unreachable));
    }
}
