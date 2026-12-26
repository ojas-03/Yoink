//! The rights the user has in File Explorer, for a Yoink that runs as
//! administrator (phase-5b plan T2).

use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};

use windows::Win32::Foundation::{E_FAIL, HANDLE};
use windows::Win32::Security::{
    CreateRestrictedToken, CreateWellKnownSid, DISABLE_MAX_PRIVILEGE, DuplicateTokenEx,
    GetTokenInformation, PSID, SID_AND_ATTRIBUTES, SecurityImpersonation, TOKEN_ACCESS_MASK,
    TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE, TOKEN_ELEVATION, TOKEN_IMPERSONATE, TOKEN_QUERY,
    TOKEN_TYPE, TokenElevation, TokenImpersonation, WinBuiltinAdministratorsSid,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    SetThreadToken,
};
use windows::Win32::UI::WindowsAndMessaging::{GetShellWindow, GetWindowThreadProcessId};
use windows::core::Result;
use yoink_platform::UserRights;

/// File Explorer's rights. It also sees the network drives of the user, which
/// an administrator program does not.
#[derive(Debug, Clone, Copy)]
pub struct WinUserRights {
    /// This process has more rights than its user has otherwise.
    elevated: bool,
}

impl WinUserRights {
    /// The rights of the user of this session.
    pub fn new() -> Self {
        // When Windows does not say, the careful way.
        let elevated = own_token(TOKEN_QUERY).and_then(|token| is_elevated(&token));
        Self {
            elevated: elevated.unwrap_or(true),
        }
    }
}

impl Default for WinUserRights {
    fn default() -> Self {
        Self::new()
    }
}

impl UserRights for WinUserRights {
    fn run(&self, work: &mut dyn FnMut()) {
        if !self.elevated {
            return work();
        }
        // Without a File Explorer it is the user that Yoink was started by.
        let token = shell_token(TokenImpersonation).or_else(|_| limited_token());
        let taken = token.and_then(|token| Borrowed::take(&token));
        match taken {
            Ok(_borrowed) => work(),
            Err(error) => tracing::warn!(%error, "the user's rights cannot be had"),
        }
    }
}

/// While it lives, this thread has the rights of a token.
struct Borrowed;

impl Borrowed {
    fn take(token: &OwnedHandle) -> Result<Self> {
        // SAFETY: a live token for impersonation. The thread keeps its own
        // reference to it.
        unsafe { SetThreadToken(None, Some(handle(token))) }?;
        Ok(Self)
    }
}

impl Drop for Borrowed {
    fn drop(&mut self) {
        // SAFETY: gives this thread the rights of its process again.
        if let Err(error) = unsafe { SetThreadToken(None, None) } {
            tracing::error!(%error, "a thread keeps the user's rights");
        }
    }
}

fn handle(token: &OwnedHandle) -> HANDLE {
    HANDLE(token.as_raw_handle())
}

/// Takes over a handle that a call below has just filled in.
fn owned(call: impl FnOnce(&mut HANDLE) -> Result<()>) -> Result<OwnedHandle> {
    let mut handle = HANDLE::default();
    call(&mut handle)?;
    // SAFETY: the call succeeded, so the handle is open and nobody else's.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle.0) })
}

fn own_token(access: TOKEN_ACCESS_MASK) -> Result<OwnedHandle> {
    // SAFETY: the pseudo handle needs no closing; `out` is live.
    owned(|out| unsafe { OpenProcessToken(GetCurrentProcess(), access, out) })
}

fn is_elevated(token: &OwnedHandle) -> Result<bool> {
    let (mut elevation, mut len) = (TOKEN_ELEVATION::default(), 0);
    let size = size_of::<TOKEN_ELEVATION>() as u32;
    // SAFETY: `elevation` is what this class fills in, and `size` its size.
    unsafe {
        let out = Some((&raw mut elevation).cast());
        GetTokenInformation(handle(token), TokenElevation, out, size, &mut len)?;
    }
    Ok(elevation.TokenIsElevated != 0)
}

/// A token of File Explorer's, for a thread or for a new process.
pub(crate) fn shell_token(kind: TOKEN_TYPE) -> Result<OwnedHandle> {
    let mut pid = 0;
    // SAFETY: no preconditions; `pid` is live, and stays 0 without a window.
    unsafe { GetWindowThreadProcessId(GetShellWindow(), Some(&mut pid)) };
    if pid == 0 {
        return Err(E_FAIL.into());
    }
    let shell = owned(|out| {
        // SAFETY: opens a process by its id, or fails if it is gone.
        *out = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }?;
        Ok(())
    })?;
    let access = TOKEN_DUPLICATE | TOKEN_QUERY;
    // SAFETY: a live process handle; `out` is live.
    let token = owned(|out| unsafe { OpenProcessToken(handle(&shell), access, out) })?;
    copy_of(&token, kind)
}

fn copy_of(token: &OwnedHandle, kind: TOKEN_TYPE) -> Result<OwnedHandle> {
    let access = TOKEN_QUERY | TOKEN_IMPERSONATE | TOKEN_DUPLICATE | TOKEN_ASSIGN_PRIMARY;
    owned(|out| {
        // SAFETY: a live token opened for duplicating; `out` is live.
        unsafe {
            DuplicateTokenEx(
                handle(token),
                access,
                None,
                SecurityImpersonation,
                kind,
                out,
            )
        }
    })
}

/// This process' own rights without those of an administrator: no privileges,
/// and the group of administrators only counts where it is denied something.
fn limited_token() -> Result<OwnedHandle> {
    let own = own_token(TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_ASSIGN_PRIMARY)?;
    // Aligned as an SID, and larger than any.
    let mut admins = [0u32; 17];
    let mut size = size_of_val(&admins) as u32;
    let admins = PSID((&raw mut admins).cast());
    let limited = owned(|out| {
        // SAFETY: `admins` has room for `size` bytes and lives through both
        // calls; the token is live with the access this needs.
        unsafe {
            CreateWellKnownSid(WinBuiltinAdministratorsSid, None, Some(admins), &mut size)?;
            let without = [SID_AND_ATTRIBUTES {
                Sid: admins,
                Attributes: 0,
            }];
            let flags = DISABLE_MAX_PRIVILEGE;
            CreateRestrictedToken(handle(&own), flags, Some(&without), None, None, out)
        }
    })?;
    copy_of(&limited, TokenImpersonation)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use std::fs;
    use std::io::ErrorKind;
    use std::path::PathBuf;
    use std::process::Command;

    use super::*;

    /// A file that only administrators may open. Who made it can still remove
    /// it.
    struct Protected(PathBuf);

    impl Protected {
        fn new(name: &str) -> Self {
            let file = std::env::temp_dir().join(format!("yoink-{name}-{}", std::process::id()));
            fs::write(&file, "secret").unwrap();
            let only_admins = ["/inheritance:r", "/grant:r", "*S-1-5-32-544:F"];
            for change in [&["/reset"][..], &only_admins] {
                let out = Command::new("icacls").arg(&file).args(change).output();
                let out = out.unwrap();
                assert!(out.status.success(), "{out:?}");
            }
            Self(file)
        }
    }

    impl Drop for Protected {
        fn drop(&mut self) {
            let _ = Command::new("icacls").arg(&self.0).arg("/reset").output();
            let _ = fs::remove_file(&self.0);
        }
    }

    fn rights() -> WinUserRights {
        WinUserRights::new()
    }

    /// Run it as administrator too: only then has Yoink more rights.
    #[test]
    fn a_protected_file_cannot_be_read() {
        let file = Protected::new("protected");
        let rights = rights();
        let read = || fs::read(&file.0).map(|_| ()).map_err(|e| e.kind());
        let denied = Err(ErrorKind::PermissionDenied);
        let ours = if rights.elevated { Ok(()) } else { denied };
        assert_eq!(read(), ours);
        // File Explorer runs as administrator only where that is all there
        // is.
        let shell = shell_token(TokenImpersonation).and_then(|token| is_elevated(&token));
        let theirs = if shell.unwrap_or(false) {
            Ok(())
        } else {
            denied
        };
        let read_as_user = (&rights as &dyn UserRights).with(read);
        assert_eq!(read_as_user, Some(theirs));
        // And this thread is itself again.
        assert_eq!(read(), ours);
    }

    /// Before File Explorer has started, and after it has crashed.
    #[test]
    fn a_protected_file_cannot_be_read_without_file_explorer_either() {
        let file = Protected::new("without");
        let token = limited_token().unwrap();
        let borrowed = Borrowed::take(&token).unwrap();
        let error = fs::read(&file.0).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::PermissionDenied);
        drop(borrowed);
        assert_eq!(fs::read(&file.0).is_ok(), rights().elevated);
    }

    #[test]
    fn ordinary_files_are_read_as_before() {
        let file = std::env::temp_dir().join(format!("yoink-ordinary-{}", std::process::id()));
        fs::write(&file, "mine").unwrap();
        let rights: &dyn UserRights = &rights();
        assert_eq!(rights.with(|| fs::read(&file).unwrap()).unwrap(), b"mine");
        fs::remove_file(&file).unwrap();
    }

    #[test]
    fn a_panic_gives_the_rights_back_too() {
        let token = limited_token().unwrap();
        let panicked = std::panic::catch_unwind(|| {
            let _borrowed = Borrowed::take(&token).unwrap();
            panic!("on purpose");
        });
        assert!(panicked.is_err());
        // SAFETY: opens this thread's token, of which there is none now.
        let borrowed = owned(|out| unsafe {
            use windows::Win32::System::Threading::{GetCurrentThread, OpenThreadToken};
            OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, true, out)
        });
        assert!(borrowed.is_err());
    }
}
