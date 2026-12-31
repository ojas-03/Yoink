//! Windows starts Yoink when its user signs in. That is a scheduled task, as the usual list
//! of programs has none that need administrator rights.

use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{
    CloseHandle, E_FAIL, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, HANDLE, HLOCAL, LocalFree,
    VARIANT_FALSE,
};
use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize,
};
use windows::Win32::System::RemoteDesktop::{
    WTS_CURRENT_SESSION, WTSFreeMemory, WTSQuerySessionInformationW, WTSUserName,
};
use windows::Win32::System::TaskScheduler::{
    IExecAction, ILogonTrigger, ITaskDefinition, ITaskFolder, ITaskService, TASK_ACTION_EXEC,
    TASK_CREATE_OR_UPDATE, TASK_CREATION, TASK_ENUM_HIDDEN, TASK_INSTANCES_IGNORE_NEW,
    TASK_LOGON_INTERACTIVE_TOKEN, TASK_RUNLEVEL_HIGHEST, TASK_TRIGGER_LOGON, TaskScheduler,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::System::WindowsProgramming::GetUserNameW;
use windows::Win32::UI::Shell::{FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, SHGetKnownFolderPath};
use windows::core::{BSTR, Error, Interface as _, PWSTR, Result};
use yoink_platform::{Autostart, StartState};

/// Where the tasks are, one for each user, with his number as its name.
const FOLDER: &str = "Yoink";
/// The class of all programs that somebody has started himself.
const NORMAL_PRIORITY: i32 = 4;

/// The Win32 [`Autostart`].
#[derive(Debug)]
pub struct WinAutostart {
    exe: PathBuf,
    argument: String,
}

impl WinAutostart {
    /// Windows is to start `exe` with this argument.
    pub fn new(exe: PathBuf, argument: impl Into<String>) -> Self {
        let argument = argument.into();
        Self { exe, argument }
    }

    /// The task as Windows gets it. Much of what one says by itself is wrong for Yoink: on
    /// batteries none would start, after three days it would be ended, and all other
    /// programs would come before it.
    fn task(&self, tasks: &ITaskService, exe: &Path, user: &BSTR) -> Result<ITaskDefinition> {
        let text = |text: &str| BSTR::from(text);
        // SAFETY: calls to objects of our own, with texts that live as long.
        unsafe {
            let task = tasks.NewTask(0)?;
            let about = task.RegistrationInfo()?;
            about.SetAuthor(&text("Yoink"))?;
            about.SetDescription(&text(
                "Starts Yoink when you sign in. Yoink's settings turn this on and off.",
            ))?;
            let who = task.Principal()?;
            who.SetUserId(user)?;
            who.SetLogonType(TASK_LOGON_INTERACTIVE_TOKEN)?;
            who.SetRunLevel(TASK_RUNLEVEL_HIGHEST)?;
            let how = task.Settings()?;
            how.SetDisallowStartIfOnBatteries(VARIANT_FALSE)?;
            how.SetStopIfGoingOnBatteries(VARIANT_FALSE)?;
            how.SetExecutionTimeLimit(&text("PT0S"))?;
            how.SetPriority(NORMAL_PRIORITY)?;
            how.SetMultipleInstances(TASK_INSTANCES_IGNORE_NEW)?;
            how.IdleSettings()?.SetStopOnIdleEnd(VARIANT_FALSE)?;
            let when = task.Triggers()?.Create(TASK_TRIGGER_LOGON)?;
            when.cast::<ILogonTrigger>()?.SetUserId(user)?;
            let what = task.Actions()?.Create(TASK_ACTION_EXEC)?;
            let what = what.cast::<IExecAction>()?;
            what.SetPath(&text(&exe.to_string_lossy()))?;
            what.SetArguments(&text(&self.argument))?;
            Ok(task)
        }
    }

    /// Gives the task to Windows. Its user may read it. Only administrators may change it:
    /// what it names is started with their rights.
    fn hand_in(
        &self,
        tasks: &ITaskService,
        folder: &ITaskFolder,
        how: TASK_CREATION,
    ) -> Result<()> {
        let exe = protected_place(&self.exe).ok_or(E_FAIL)?;
        let user = BSTR::from(own_number()?);
        let task = self.task(tasks, &exe, &user)?;
        let rights = format!("D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FR;;;{user})");
        let (none, rights) = (VARIANT::default(), VARIANT::from(rights.as_str()));
        let logon = TASK_LOGON_INTERACTIVE_TOKEN;
        // SAFETY: as above.
        let done = unsafe {
            folder.RegisterTaskDefinition(&user, &task, how.0, &none, &none, logon, &rights)
        };
        match done {
            // When Windows only looks at it, it gives nothing back.
            Err(error) if error.code().is_err() => Err(error),
            _ => Ok(()),
        }
    }

    /// Whether the task of this user is there, and starts this Yoink and not another copy.
    fn is_on(&self, tasks: &ITaskService) -> Result<bool> {
        let Some(exe) = protected_place(&self.exe) else {
            return Ok(false);
        };
        let path = format!("\\{FOLDER}\\{}", own_number()?);
        // SAFETY: as above, and a live variable.
        unsafe {
            let task = match tasks.GetFolder(&"\\".into())?.GetTask(&path.into()) {
                Err(error) if is_missing(&error) => return Ok(false),
                task => task?,
            };
            let what = task.Definition()?.Actions()?.get_Item(1)?;
            let mut named = BSTR::new();
            what.cast::<IExecAction>()?.Path(&mut named)?;
            let same = named.to_string().to_lowercase() == exe.to_string_lossy().to_lowercase();
            Ok(same && task.Enabled()?.as_bool())
        }
    }

    fn turn(&self, tasks: &ITaskService, on: bool) -> Result<()> {
        // SAFETY: as above.
        unsafe {
            let root = tasks.GetFolder(&"\\".into())?;
            let folder = root.GetFolder(&FOLDER.into());
            if on {
                let folder = match folder {
                    Err(error) if is_missing(&error) => {
                        root.CreateFolder(&FOLDER.into(), &VARIANT::default())
                    }
                    folder => folder,
                };
                return self.hand_in(tasks, &folder?, TASK_CREATE_OR_UPDATE);
            }
            let user = BSTR::from(own_number()?);
            match folder.and_then(|folder| folder.DeleteTask(&user, 0)) {
                Err(error) if !is_missing(&error) => Err(error),
                _ => Ok(()),
            }
        }
    }
}

/// Takes away the tasks of all users, before Yoink is removed from this PC. It needs
/// administrator rights.
pub fn start_nobody() -> std::result::Result<(), String> {
    let remove = |tasks: &ITaskService| {
        // SAFETY: calls to objects of our own.
        unsafe {
            let root = tasks.GetFolder(&"\\".into())?;
            let folder = match root.GetFolder(&FOLDER.into()) {
                Err(error) if is_missing(&error) => return Ok(()),
                folder => folder?,
            };
            let all = folder.GetTasks(TASK_ENUM_HIDDEN.0)?;
            // The list is made once, and counts from 1.
            let names = (1..=all.Count()?).map(|n| all.get_Item(&VARIANT::from(n))?.Name());
            for name in names.collect::<Result<Vec<BSTR>>>()? {
                folder.DeleteTask(&name, 0)?;
            }
            root.DeleteFolder(&FOLDER.into(), 0)
        }
    };
    with_tasks(remove).map_err(|error| error.to_string())
}

impl Autostart for WinAutostart {
    fn state(&self) -> StartState {
        if protected_place(&self.exe).is_none() {
            return StartState::NotFromHere;
        }
        if !is_of_this_session() {
            return StartState::NotForThisUser;
        }
        match with_tasks(|tasks| self.is_on(tasks)) {
            Ok(true) => StartState::On,
            Ok(false) => StartState::Off,
            Err(error) => {
                tracing::warn!(%error, "Windows does not say whether it starts Yoink");
                StartState::Off
            }
        }
    }

    fn set(&self, on: bool) -> std::result::Result<(), String> {
        with_tasks(|tasks| self.turn(tasks, on)).map_err(|error| error.to_string())
    }
}

/// Does `work` with the tasks of Windows, on a thread of its own: nobody knows how COM is
/// set up on the one that asks.
fn with_tasks<T: Send>(work: impl FnOnce(&ITaskService) -> Result<T> + Send) -> Result<T> {
    let begin = || {
        let none = VARIANT::default();
        // SAFETY: COM is set up on this thread.
        unsafe {
            let tasks: ITaskService = CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER)?;
            tasks.Connect(&none, &none, &none, &none)?;
            Ok(tasks)
        }
    };
    let all = move || {
        // SAFETY: a thread of our own, and no object of COM is left at the end.
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            let done = begin().and_then(|tasks| work(&tasks));
            CoUninitialize();
            done
        }
    };
    let ended = std::thread::scope(|scope| scope.spawn(all).join());
    ended.unwrap_or_else(|_| Err(E_FAIL.into()))
}

fn is_missing(error: &Error) -> bool {
    let missing = [ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND];
    missing.iter().any(|code| code.to_hresult() == error.code())
}

/// Where `exe` really is, if that is in the folder for programs. Only administrators can
/// write there. Anywhere else a program of the user could take the place of Yoink, and
/// would get administrator rights with the next start, without a question.
pub fn protected_place(exe: &Path) -> Option<PathBuf> {
    let real = |path: &Path| std::fs::canonicalize(path).ok();
    let (exe, programs) = (real(exe)?, real(&programs()?)?);
    let plain = |path: PathBuf| {
        let text = path.to_str()?.strip_prefix(r"\\?\")?;
        Some(PathBuf::from(text))
    };
    exe.starts_with(programs).then_some(exe).and_then(plain)
}

fn programs() -> Option<PathBuf> {
    // SAFETY: Windows gives a text that is ours to free.
    unsafe {
        let text = SHGetKnownFolderPath(&FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, None).ok()?;
        let path = text.to_string().ok();
        CoTaskMemFree(Some(text.as_ptr().cast()));
        path.map(PathBuf::from)
    }
}

/// The number (SID) of the user whose rights Yoink has, as text.
fn own_number() -> Result<String> {
    // Such a number has 68 bytes at most.
    let mut about = [0u64; 32];
    // SAFETY: live variables that say their size, a handle that is closed at the end, and
    // a text that is ours to free.
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)?;
        let (to, size) = (about.as_mut_ptr().cast(), size_of_val(&about) as u32);
        let mut len = 0;
        let asked = GetTokenInformation(token, TokenUser, Some(to), size, &mut len);
        let _ = CloseHandle(token);
        asked?;
        let user = &*about.as_ptr().cast::<TOKEN_USER>();
        let mut text = PWSTR::null();
        ConvertSidToStringSidW(user.User.Sid, &mut text)?;
        let number = text.to_string();
        LocalFree(Some(HLOCAL(text.as_ptr().cast())));
        Ok(number?)
    }
}

/// Whether Yoink has the rights of the user who has signed in. One without administrator
/// rights lends them from somebody else, and then the task would be for that one.
fn is_of_this_session() -> bool {
    let mut own = [0u16; 257];
    // SAFETY: live variables that say their size, and a text that is ours to free.
    unsafe {
        let (mut text, mut bytes) = (PWSTR::null(), 0);
        let session = WTS_CURRENT_SESSION;
        let asked = WTSQuerySessionInformationW(None, session, WTSUserName, &mut text, &mut bytes);
        if asked.is_err() {
            return false;
        }
        let here = text.to_string().unwrap_or_default();
        WTSFreeMemory(text.as_ptr().cast());
        let mut len = own.len() as u32;
        if GetUserNameW(Some(PWSTR(own.as_mut_ptr())), &mut len).is_err() {
            return false;
        }
        let own = String::from_utf16_lossy(&own[..(len as usize).saturating_sub(1)]);
        here.to_lowercase() == own.to_lowercase()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use windows::Win32::System::TaskScheduler::TASK_VALIDATE_ONLY;

    use super::*;

    /// A program that is there on every PC.
    fn installed() -> WinAutostart {
        let folder = programs().unwrap().join("Internet Explorer");
        WinAutostart::new(folder.join("iexplore.exe"), "--with-windows")
    }

    /// Windows looks at the task but does not take it.
    #[test]
    fn windows_likes_the_task() {
        let start = installed();
        let text = with_tasks(|tasks| {
            // SAFETY: calls to objects of our own.
            unsafe {
                let root = tasks.GetFolder(&"\\".into())?;
                start.hand_in(tasks, &root, TASK_VALIDATE_ONLY)?;
                let exe = protected_place(&start.exe).ok_or(E_FAIL)?;
                let task = start.task(tasks, &exe, &own_number()?.into())?;
                let mut text = BSTR::new();
                task.XmlText(&mut text)?;
                Ok(text.to_string())
            }
        });
        let text = text.unwrap();
        for part in [
            "<DisallowStartIfOnBatteries>false<",
            "<StopIfGoingOnBatteries>false<",
            "<StopOnIdleEnd>false<",
            "<ExecutionTimeLimit>PT0S<",
            "<Priority>4<",
            "<MultipleInstancesPolicy>IgnoreNew<",
            "<RunLevel>HighestAvailable<",
            "<LogonType>InteractiveToken<",
            "<LogonTrigger>",
            "<Arguments>--with-windows<",
            r"\Internet Explorer\iexplore.exe<",
        ] {
            assert!(text.contains(part), "{part} is not in {text}");
        }
        assert!(text.matches("<UserId>S-1-5-").count() >= 2, "{text}");
    }

    /// Nothing is there that would have to be found, and none is made.
    #[test]
    fn it_is_off_at_first() {
        assert_eq!(installed().state(), StartState::Off);
    }

    #[test]
    fn a_folder_that_anybody_may_write_to_is_refused() {
        let folder = std::env::temp_dir().join(format!("yoink-start-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let exe = folder.join("yoink-app.exe");
        std::fs::write(&exe, b"").unwrap();
        let start = WinAutostart::new(exe.clone(), "--with-windows");
        assert_eq!(start.state(), StartState::NotFromHere);
        assert!(start.set(true).is_err());
        // Nor by a way around it.
        let from_root: PathBuf = exe.components().skip(2).collect();
        let around = programs().unwrap().join("..").join(from_root);
        assert_eq!(protected_place(&around), None);
        assert_eq!(protected_place(&folder.join("gone.exe")), None);
        std::fs::remove_dir_all(&folder).unwrap();
    }
}
