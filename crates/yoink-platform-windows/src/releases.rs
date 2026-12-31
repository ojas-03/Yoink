//! The files of a release from GitHub, by Windows' own HTTP client: it knows the proxies
//! of this PC and whom it trusts.

use std::ffi::c_void;
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs as _};
use std::ops::ControlFlow;
use std::ptr;
use std::sync::mpsc;
use std::time::Duration;

use windows::Win32::Networking::WinHttp::{
    URL_COMPONENTS, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_SECURE,
    WINHTTP_INTERNET_SCHEME_HTTPS, WINHTTP_OPEN_REQUEST_FLAGS, WINHTTP_OPTION_REDIRECT_POLICY,
    WINHTTP_OPTION_REDIRECT_POLICY_NEVER, WINHTTP_OPTION_RESOLUTION_HOSTNAME,
    WINHTTP_QUERY_CONTENT_LENGTH, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_FLAG_NUMBER64,
    WINHTTP_QUERY_LOCATION, WINHTTP_QUERY_STATUS_CODE, WinHttpCloseHandle, WinHttpConnect,
    WinHttpCrackUrl, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryHeaders, WinHttpReadData,
    WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetOption, WinHttpSetTimeouts,
};
use windows::core::{Error, HSTRING, PCWSTR, Result, w};
use yoink_platform::{GetError, Releases};

/// Where Yoink's releases are.
const YOINK: &str = "https://github.com/ojas-03/Yoink";
/// How long finding, reaching, asking and answering may take, each, in milliseconds.
const PATIENCE_MS: i32 = 15_000;
/// How long a server with several addresses has to let one in at one of them.
const KNOCK: Duration = Duration::from_secs(4);
/// How often one may be sent on to somewhere else.
const MOVES: usize = 5;
/// How much is read at once.
const PIECE: usize = 64 << 10;
const FOUND: u32 = 200;
const MOVED: [u32; 5] = [301, 302, 303, 307, 308];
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

/// Where something is.
#[derive(Debug, Clone, PartialEq)]
struct Place {
    /// Nobody on the way can read or change what comes from there.
    safe: bool,
    host: HSTRING,
    port: u16,
    path: HSTRING,
}

impl Place {
    fn of(url: &str) -> Result<Self> {
        let text: Vec<u16> = url.encode_utf16().collect();
        let mut about = URL_COMPONENTS {
            dwStructSize: size_of::<URL_COMPONENTS>() as u32,
            // Asks for a pointer into `text` instead of a copy.
            dwHostNameLength: u32::MAX,
            dwUrlPathLength: u32::MAX,
            ..Default::default()
        };
        // SAFETY: a live text, and a structure that says its size. The pointers it gets
        // lead into the text, with the lengths beside them.
        unsafe {
            WinHttpCrackUrl(&text, 0, &mut about)?;
            let part = |at: windows::core::PWSTR, length: u32| {
                HSTRING::from_wide(std::slice::from_raw_parts(at.0, length as usize))
            };
            Ok(Self {
                safe: about.nScheme == WINHTTP_INTERNET_SCHEME_HTTPS,
                host: part(about.lpszHostName, about.dwHostNameLength),
                port: about.nPort,
                path: part(about.lpszUrlPath, about.dwUrlPathLength),
            })
        }
    }

    /// Where it sends one on to. `None` from a safe place to one that is not.
    fn moved(&self, to: &str) -> Option<Self> {
        if to.starts_with('/') && !to.starts_with("//") {
            let here = self.clone();
            return Some(Self {
                path: to.into(),
                ..here
            });
        }
        let next = Self::of(to).ok()?;
        (next.safe || !self.safe).then_some(next)
    }

    /// The first of its addresses that lets one in, if it has several. One of them can be
    /// dead, and Windows tries only that one for longer than anybody waits.
    fn open_door(&self) -> Option<IpAddr> {
        let all = (self.host.to_string(), self.port).to_socket_addrs().ok()?;
        let all: Vec<SocketAddr> = all.collect();
        if all.len() < 2 {
            return None;
        }
        let (tell, first) = mpsc::channel();
        for at in all {
            let tell = tell.clone();
            std::thread::spawn(move || {
                if TcpStream::connect_timeout(&at, KNOCK).is_ok() {
                    let _ = tell.send(at.ip());
                }
            });
        }
        drop(tell);
        first.recv().ok()
    }
}

/// What a server says.
enum Answer {
    File(std::result::Result<Vec<u8>, GetError>),
    Moved(String),
}

/// What is at `url`. The outer error is that of a call: nobody is there, or no longer.
fn get(
    url: &str,
    limit: u64,
    progress: &mut dyn FnMut(u64, Option<u64>) -> ControlFlow<()>,
) -> Result<std::result::Result<Vec<u8>, GetError>> {
    let mut place = Place::of(url)?;
    for _ in 0..=MOVES {
        let door = place.open_door();
        let answer = match ask(&place, door, limit, progress) {
            // Behind a proxy that address may be of no use.
            Err(_) if door.is_some() => ask(&place, None, limit, progress),
            answer => answer,
        };
        match answer? {
            Answer::File(file) => return Ok(file),
            Answer::Moved(to) => match place.moved(&to) {
                Some(next) => place = next,
                None => break,
            },
        }
    }
    Ok(Err(GetError::Unreachable))
}

/// Asks once, at that address if there is one.
fn ask(
    place: &Place,
    door: Option<IpAddr>,
    limit: u64,
    progress: &mut dyn FnMut(u64, Option<u64>) -> ControlFlow<()>,
) -> Result<Answer> {
    // SAFETY: live texts and buffers that say their sizes. Each handle lives longer than
    // those that were made from it.
    unsafe {
        let none = PCWSTR::null();
        let proxy = WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY;
        let session = Handle::new(WinHttpOpen(w!("Yoink"), proxy, none, none, 0))?;
        let ms = PATIENCE_MS;
        WinHttpSetTimeouts(session.0, ms, ms, ms, ms)?;
        let server = Handle::new(WinHttpConnect(session.0, &place.host, place.port, 0))?;
        let how = if place.safe {
            WINHTTP_FLAG_SECURE
        } else {
            WINHTTP_OPEN_REQUEST_FLAGS::default()
        };
        let (what, kinds) = (&place.path, ptr::null());
        let asked = WinHttpOpenRequest(server.0, w!("GET"), what, none, none, kinds, how);
        let asked = Handle::new(asked)?;
        // The next server has addresses of its own, so it is not followed by itself.
        let never = WINHTTP_OPTION_REDIRECT_POLICY_NEVER.to_ne_bytes();
        WinHttpSetOption(Some(asked.0), WINHTTP_OPTION_REDIRECT_POLICY, Some(&never))?;
        if let Some(door) = door {
            // Whom it trusts still goes by the name. An older Windows does not know this
            // option; there it is as it always was.
            let text = format!("{door}\0").encode_utf16().collect::<Vec<_>>();
            let bytes: Vec<u8> = text.into_iter().flat_map(u16::to_ne_bytes).collect();
            let option = WINHTTP_OPTION_RESOLUTION_HOSTNAME;
            let _ = WinHttpSetOption(Some(asked.0), option, Some(&bytes));
        }
        WinHttpSendRequest(asked.0, None, None, 0, 0, 0)?;
        WinHttpReceiveResponse(asked.0, ptr::null_mut())?;
        Ok(
            match number(&asked, WINHTTP_QUERY_STATUS_CODE).unwrap_or(0) as u32 {
                FOUND => Answer::File(read(&asked, limit, progress)?),
                NOT_FOUND => Answer::File(Err(GetError::Missing)),
                moved if MOVED.contains(&moved) => text(&asked, WINHTTP_QUERY_LOCATION)
                    .map_or(Answer::File(Err(GetError::Unreachable)), Answer::Moved),
                _ => Answer::File(Err(GetError::Unreachable)),
            },
        )
    }
}

/// The file that comes after the head of the answer.
fn read(
    asked: &Handle,
    limit: u64,
    progress: &mut dyn FnMut(u64, Option<u64>) -> ControlFlow<()>,
) -> Result<std::result::Result<Vec<u8>, GetError>> {
    let all = number(asked, WINHTTP_QUERY_CONTENT_LENGTH);
    if all.is_some_and(|all| all > limit) {
        return Ok(Err(GetError::TooLarge));
    }
    let (mut file, mut piece) = (Vec::new(), vec![0u8; PIECE]);
    loop {
        let mut got = 0;
        let (to, room) = (piece.as_mut_ptr().cast(), PIECE as u32);
        // SAFETY: a live buffer that says its size.
        unsafe { WinHttpReadData(asked.0, to, room, &mut got) }?;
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

/// A text in the head of the answer.
fn text(asked: &Handle, what: u32) -> Option<String> {
    let mut room = [0u16; 4096];
    let (mut bytes, mut index) = (size_of_val(&room) as u32, 0);
    let to = Some(room.as_mut_ptr().cast());
    // SAFETY: a live buffer that says its size in bytes. Afterwards that is the size of
    // the text.
    let got =
        unsafe { WinHttpQueryHeaders(asked.0, what, PCWSTR::null(), to, &mut bytes, &mut index) };
    got.ok()?;
    String::from_utf16(room.get(..bytes as usize / 2)?).ok()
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
                // Somebody who only knocks says nothing.
                let (mut caller, mut lines, first) = loop {
                    let (caller, _) = door.accept().unwrap();
                    let mut lines = BufReader::new(caller.try_clone().unwrap()).lines();
                    if let Some(first) = lines.next() {
                        break (caller, lines, first.unwrap());
                    }
                };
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

    /// GitHub sends one on to another server, over TLS; the small server here does neither.
    #[test]
    #[ignore = "asks GitHub"]
    fn github_answers() {
        let github = GitHubReleases::of(YOINK);
        let mut any = |_, _| ControlFlow::Continue(());
        let old = Some("0.3.0-alpha.1");
        let sums = github.get(old, "SHA256SUMS.txt", 10_000, &mut any);
        let sums = String::from_utf8(sums.unwrap()).unwrap();
        assert!(sums.contains("windows-x64.zip"), "{sums}");
        let none = github.get(old, "no-such-file", 10_000, &mut any);
        assert_eq!(none, Err(GetError::Missing));
        let program = github.get(old, "yoink-app.exe", 100_000_000, &mut any);
        assert!(program.unwrap().starts_with(b"MZ"));
    }

    #[test]
    fn it_goes_where_it_is_sent_but_never_from_a_safe_place_to_another() {
        let safe = Place::of("https://one.example/a/b?c=d").unwrap();
        assert_eq!((safe.safe, safe.port), (true, 443));
        assert_eq!(
            (safe.host.to_string(), safe.path.to_string()),
            ("one.example".into(), "/a/b?c=d".into())
        );
        let next = safe.moved("/x?y=z").unwrap();
        assert_eq!(next, Place::of("https://one.example/x?y=z").unwrap());
        let next = safe.moved("https://two.example:8443/x").unwrap();
        assert_eq!(
            (next.host.to_string(), next.port),
            ("two.example".into(), 8443)
        );
        assert_eq!(safe.moved("http://one.example/x"), None);
        assert_eq!(safe.moved("nonsense"), None);
        let open = Place::of("http://one.example/").unwrap();
        assert!(open.moved("http://two.example/").is_some());
    }

    /// `localhost` has two addresses, and here only one of them lets anybody in.
    #[test]
    fn a_dead_address_does_not_matter() {
        let (releases, heard) = server(vec![answer("200 OK", b"here")]);
        let by_name = releases.repository.replace("127.0.0.1", "localhost");
        let place = Place::of(&by_name).unwrap();
        let all = ("localhost", place.port).to_socket_addrs().unwrap().count();
        if all > 1 {
            assert_eq!(place.open_door(), Some(IpAddr::from([127, 0, 0, 1])));
        }
        let mut any = |_, _| ControlFlow::Continue(());
        let got = GitHubReleases::of(by_name).get(None, "x", 100, &mut any);
        assert_eq!(got, Ok(b"here".to_vec()));
        heard.join().unwrap();
        // One address: there is nothing to choose from.
        assert_eq!(Place::of(&releases.repository).unwrap().open_door(), None);
    }

    /// Whoever is sent around in circles has to stop at some time.
    #[test]
    fn it_does_not_go_in_circles() {
        let moved = answer("302 Found\r\nLocation: /round\r\nContent-Length: 0", b"");
        let (releases, heard) = server(vec![moved; MOVES + 1]);
        let mut any = |_, _| ControlFlow::Continue(());
        let got = releases.get(None, "x", 100, &mut any);
        assert_eq!(got, Err(GetError::Unreachable));
        assert_eq!(heard.join().unwrap().len(), MOVES + 1);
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
