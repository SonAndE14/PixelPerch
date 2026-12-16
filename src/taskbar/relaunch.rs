//! How a window asks Windows' taskbar to show and reopen its app: the
//! `RelaunchCommand`, `RelaunchDisplayNameResource` and
//! `RelaunchIconResource` it sets beside its app id. A browser gives each
//! profile's windows that profile's.

use windows::Win32::Foundation::{HWND, PROPERTYKEY};
use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow, SW_SHOWNORMAL};
use windows::core::{GUID, HSTRING, PCWSTR, w};

use super::jumplist::{expand_env, resolve_indirect_string};

const APP_MODEL: GUID = GUID::from_u128(0x9f4c2855_9f79_4b39_a8d0_e1d42de1d5f3);
const PKEY_RELAUNCH_COMMAND: PROPERTYKEY = PROPERTYKEY { fmtid: APP_MODEL, pid: 2 };
const PKEY_RELAUNCH_ICON: PROPERTYKEY = PROPERTYKEY { fmtid: APP_MODEL, pid: 3 };
const PKEY_RELAUNCH_NAME: PROPERTYKEY = PROPERTYKEY { fmtid: APP_MODEL, pid: 4 };

/// What reopens an app as one of its windows would.
#[derive(Clone, Debug, PartialEq)]
pub struct Launch {
    pub file: String,
    pub args: String,
}

/// What reopens a window's app as that window would (Chrome: the same
/// profile), and its name, when the window says.
pub fn of_window(hwnd: isize) -> Option<(Launch, Option<String>)> {
    unsafe {
        let store: IPropertyStore = SHGetPropertyStoreForWindow(HWND(hwnd as *mut _)).ok()?;
        let cmd = store.GetValue(&PKEY_RELAUNCH_COMMAND).ok()?.to_string();
        let (file, args) = split_command(&cmd)?;
        let name = store.GetValue(&PKEY_RELAUNCH_NAME).ok().map(|v| resolve_indirect_string(&v.to_string())).filter(|s| !s.is_empty());
        Some((Launch { file, args }, name))
    }
}

/// The icon a window asks the taskbar to show for it (Chrome: its
/// profile's, with the picture), as an icon source.
pub fn icon(hwnd: isize) -> Option<String> {
    let res = unsafe {
        let store: IPropertyStore = SHGetPropertyStoreForWindow(HWND(hwnd as *mut _)).ok()?;
        store.GetValue(&PKEY_RELAUNCH_ICON).ok()?.to_string()
    };
    let (path, index) = icon_resource(&res)?;
    Some(super::icons::file_icon_source(&path, index))
}

/// `"<file>,<index>"` (or just the file) as a file and icon index.
fn icon_resource(res: &str) -> Option<(String, i32)> {
    let res = res.trim().trim_matches('"');
    let (path, index) = match res.rsplit_once(',') {
        Some((p, i)) if i.trim().parse::<i32>().is_ok() => (p, i.trim().parse().unwrap_or(0)),
        _ => (res, 0),
    };
    let path = expand_env(path.trim().trim_matches('"'));
    (!path.is_empty()).then_some((path, index))
}

/// A command line's program and the rest.
fn split_command(cmd: &str) -> Option<(String, String)> {
    let cmd = cmd.trim();
    let (file, rest) = match cmd.strip_prefix('"') {
        Some(q) => {
            let end = q.find('"')?;
            (&q[..end], &q[end + 1..])
        }
        None => cmd.split_once(' ').unwrap_or((cmd, "")),
    };
    (!file.is_empty()).then(|| (file.to_string(), rest.trim().to_string()))
}

/// Opens the app; false when Windows couldn't.
pub fn open(l: &Launch) -> bool {
    let args = HSTRING::from(l.args.as_str());
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
        let done = ShellExecuteW(None, w!("open"), &HSTRING::from(l.file.as_str()), &args, PCWSTR::null(), SW_SHOWNORMAL);
        // Above 32 is success.
        done.0 as usize > 32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_relaunch_icon_names_its_file_and_index() {
        assert_eq!(icon_resource(r"C:\P\Google Profile.ico"), Some((r"C:\P\Google Profile.ico".into(), 0)));
        assert_eq!(icon_resource(r#""C:\A, B\app.exe",-101"#), Some((r"C:\A, B\app.exe".into(), -101)));
        assert_eq!(icon_resource(r"C:\A, B\x.ico"), Some((r"C:\A, B\x.ico".into(), 0)));
        assert_eq!(icon_resource(""), None);
    }

    #[test]
    fn commands_split_into_program_and_arguments() {
        assert_eq!(
            split_command(r#""C:\Program Files\Google\Chrome\Application\chrome.exe" --profile-directory="Profile 11""#),
            Some((r"C:\Program Files\Google\Chrome\Application\chrome.exe".into(), r#"--profile-directory="Profile 11""#.into()))
        );
        assert_eq!(split_command(r"C:\x.exe -n"), Some((r"C:\x.exe".into(), "-n".into())));
        assert_eq!(split_command(r"C:\x.exe"), Some((r"C:\x.exe".into(), String::new())));
        assert_eq!(split_command(""), None);
    }
}
