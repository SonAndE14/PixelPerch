//! Windows Jump Lists for the dock's right-click app menus: queries
//! `IApplicationDocumentLists` for Recent/Frequent items and reads
//! `.customDestinations-ms` (tasks and custom categories) and
//! `.automaticDestinations-ms` (pinned items) on demand with size and time
//! caps, launching items through their shell link or shell item.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, PROPERTYKEY};
use windows::Win32::Graphics::Direct2D::ID2D1Bitmap1;
use windows::Win32::Storage::FileSystem::{FILE_FLAGS_AND_ATTRIBUTES, GetDriveTypeW};
use windows::Win32::Storage::Packaging::Appx::{GetPackagePathByFullName, GetPackagesByPackageFamily};
use windows::Win32::System::Com::StructuredStorage::{IStorage, PROPVARIANT, PropVariantToBoolean, StgOpenStorage};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, CLSCTX_LOCAL_SERVER, CoCreateInstance, CoTaskMemFree, IPersistFile, IPersistStream,
    IStream, STGM_READ, STGM_SHARE_DENY_WRITE, STGM_SHARE_EXCLUSIVE, STATFLAG_NONAME, STATSTG, STREAM_SEEK_CUR,
    STREAM_SEEK_SET,
};
use windows::Win32::UI::Shell::Common::{ITEMIDLIST, IObjectArray};
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
use windows::Win32::UI::Shell::{
    ADLT_FREQUENT, ADLT_RECENT, AO_NONE, APPDOCLISTTYPE, ApplicationActivationManager,
    ApplicationDocumentLists, CMF_DEFAULTONLY, CMINVOKECOMMANDINFO, ExtractIconExW,
    FOLDERID_LocalAppData, FOLDERID_ProgramFilesX64, FOLDERID_ProgramFilesX86, FOLDERID_RoamingAppData,
    FOLDERID_System, FOLDERID_SystemX86, FOLDERID_UserProgramFiles, FOLDERID_Windows, IApplicationActivationManager,
    IApplicationDocumentLists, IContextMenu, ILGetSize, IShellItem, IShellLinkW, KF_FLAG_DEFAULT,
    SEE_MASK_FLAG_NO_UI, SEE_MASK_INVOKEIDLIST, SHCreateItemFromIDList, SHCreateMemStream, SHFILEINFOW,
    SHGFI_ICON, SHGFI_LARGEICON, SHGFI_PIDL, SHGFI_SMALLICON, SHGetFileInfoW, SHGetIDListFromObject,
    SHGetKnownFolderPath, SHLoadIndirectString, SHELLEXECUTEINFOW, SIGDN_FILESYSPATH, SIGDN_NORMALDISPLAY,
    ShellExecuteExW, ShellLink,
};
use windows::Win32::UI::WindowsAndMessaging::{
    ASFW_ANY, AllowSetForegroundWindow, CreatePopupMenu, DestroyMenu, DestroyIcon, GET_MENU_DEFAULT_ITEM_FLAGS,
    GetMenuDefaultItem, HICON, SW_SHOWNORMAL,
};
use windows::core::{GUID, HSTRING, Interface, PCSTR, PCWSTR, PWSTR};

use super::icons;
use super::pins::{self, PinTarget};
use super::tasks::TaskWindow;
use super::winwatch::PKEY_APP_USER_MODEL_ID;
use crate::log;
use crate::render::device::RenderDevice;

/// CRC-64 polynomial Windows' shell uses to name Jump List files from an AppID.
const CRC64_POLY: u64 = 0x92C6_4265_D321_39A4;
/// Category separator at the end of each block in `.customDestinations-ms`.
const CUSTOM_FOOTER: u32 = 0xBABF_FBAB;
const CUSTOM_VERSION: u32 = 2;
/// Maximum items shown from Recent/Frequent and custom/overall sections so the menu stays compact.
const MAX_KNOWN_ITEMS: usize = 5;
const MAX_CUSTOM_ITEMS: usize = 10;
const MAX_TOTAL_ITEMS: usize = 15;
/// Fail-safe caps: skip oversized Jump List files and stop reading if slow.
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
pub const LOAD_BUDGET: Duration = Duration::from_millis(120);

const PKEY_TITLE: PROPERTYKEY = PROPERTYKEY { fmtid: GUID::from_u128(0xf29f85e0_4ff9_1068_ab91_08002b27b3d9), pid: 2 };
const PKEY_IS_DEST_LIST_SEPARATOR: PROPERTYKEY =
    PROPERTYKEY { fmtid: GUID::from_u128(0x9f4c2855_9f79_4b39_a8d0_e1d42de1d5f3), pid: 6 };
const PKEY_ACTIVATION_CONTEXT: PROPERTYKEY =
    PROPERTYKEY { fmtid: GUID::from_u128(0x9f4c2855_9f79_4b39_a8d0_e1d42de1d5f3), pid: 20 };
const PKEY_DEST_LIST_LOGO_URI: PROPERTYKEY =
    PROPERTYKEY { fmtid: GUID::from_u128(0x9f4c2855_9f79_4b39_a8d0_e1d42de1d5f3), pid: 29 };
const PKEY_LINK_ARGUMENTS: PROPERTYKEY =
    PROPERTYKEY { fmtid: GUID::from_u128(0x436f2667_14e2_4feb_b30a_146c53b5b674), pid: 100 };

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum JumpAction {
    /// Serialized `IShellLinkW` stream invoked through `IContextMenu::InvokeCommand`.
    ShellLink(Vec<u8>),
    /// Serialized `ITEMIDLIST` invoked through `ShellExecuteExW(SEE_MASK_INVOKEIDLIST)`.
    Pidl(Vec<u8>),
    /// Packaged (Store/UWP) app task invoked through `IApplicationActivationManager`.
    Uwp { aumid: String, args: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JumpItem {
    pub label: String,
    pub icon_location: Option<(String, i32)>,
    /// Optional target path used only to look up a crisp shell icon.
    pub icon_target: Option<String>,
    /// Optional shell PIDL used for icon lookup on virtual/known-folder shell links.
    pub icon_pidl: Option<Vec<u8>>,
    pub action: JumpAction,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JumpSection {
    pub title: String,
    pub items: Vec<JumpItem>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct JumpList {
    pub sections: Vec<JumpSection>,
}

/// What a `.customDestinations-ms` file lists before known categories are spliced in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CustomCategory {
    Named { title: String, items: Vec<JumpItem> },
    Known(KnownCategory),
    Tasks(Vec<JumpItem>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KnownCategory {
    Frequent,
    Recent,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DestEntry {
    pub entry_id: u64,
    pub access_count: u32,
    pub last_access: u64,
    pub pin_position: i32,
    pub label: String,
}

/// Windows' AppID CRC-64 hash: reflected polynomial `0x92C64265D32139A4`,
/// initialised to `u64::MAX`, no final XOR, over uppercase UTF-16LE bytes,
/// formatted in hex without leading zeros.
pub fn appid_hash(app_id: &str) -> String {
    let mut crc = u64::MAX;
    for unit in app_id.to_uppercase().encode_utf16() {
        for b in unit.to_le_bytes() {
            crc ^= u64::from(b);
            for _ in 0..8 {
                crc = if crc & 1 != 0 { (crc >> 1) ^ CRC64_POLY } else { crc >> 1 };
            }
        }
    }
    format!("{crc:x}")
}

/// Replaces the longest matching known-folder prefix in `exe` with `{GUID}`.
pub fn normalize_known_folder(exe: &str, folders: &[(String, &str)]) -> Option<String> {
    if exe.is_empty() {
        return None;
    }
    let lower = exe.to_lowercase();
    let mut best: Option<(&str, &str)> = None;
    for (dir, guid) in folders {
        let dir_clean = dir.trim_end_matches('\\');
        if dir_clean.is_empty() {
            continue;
        }
        let prefix = format!("{}\\", dir_clean.to_lowercase());
        if lower.starts_with(&prefix) && best.is_none_or(|(b, _)| dir_clean.len() > b.len()) {
            best = Some((dir_clean, guid));
        }
    }
    best.map(|(dir, guid)| format!("{guid}{}", &exe[dir.len()..]))
}

/// Collects candidate AppIDs for an app in priority order without duplicates.
pub fn candidate_app_ids(
    win_aumid: Option<&str>,
    pin_entry: Option<&str>,
    exe: &str,
    folders: &[(String, &str)],
) -> Vec<String> {
    fn push_unique(out: &mut Vec<String>, s: &str) {
        if !s.is_empty() && !out.iter().any(|x| x.eq_ignore_ascii_case(s)) {
            out.push(s.to_string());
        }
    }
    fn push_aumid(out: &mut Vec<String>, id: &str) {
        push_unique(out, id);
        // Sub-profiled Store apps (e.g. `MSTeams_8wekyb3d8bbwe!MSTeams.Work`) keep
        // their Jump List under the base `<Family>!<AppId>` before any `.Suffix`.
        if let Some((family, mut app)) = id.split_once('!') {
            while let Some((base, _)) = app.rsplit_once('.') {
                if base.is_empty() {
                    break;
                }
                push_unique(out, &format!("{family}!{base}"));
                app = base;
            }
        }
    }

    let mut out = Vec::new();
    if let Some(id) = win_aumid {
        push_aumid(&mut out, id);
    }
    if let Some(entry) = pin_entry {
        match pins::pin_target(entry) {
            PinTarget::App(id) => push_aumid(&mut out, &id),
            PinTarget::Path(p) => {
                if p.to_lowercase().ends_with(".lnk") {
                    let keys = pins::keys_for(&p);
                    if let Some(id) = keys.aumid.as_deref() {
                        push_aumid(&mut out, id);
                    }
                    if let Some(target_exe) = keys.exe.as_deref() {
                        if let Some(norm) = normalize_known_folder(target_exe, folders) {
                            push_unique(&mut out, &norm);
                        }
                        push_unique(&mut out, target_exe);
                    }
                } else {
                    if let Some(norm) = normalize_known_folder(&p, folders) {
                        push_unique(&mut out, &norm);
                    }
                    push_unique(&mut out, &p);
                }
            }
        }
    }
    if exe.rsplit('\\').next().is_some_and(|n| n.eq_ignore_ascii_case("explorer.exe")) {
        push_unique(&mut out, "Microsoft.Windows.Explorer");
    }
    if let Some(norm) = normalize_known_folder(exe, folders) {
        push_unique(&mut out, &norm);
    }
    push_unique(&mut out, exe);
    out
}

fn known_folder_table() -> Vec<(String, &'static str)> {
    let list: [(&GUID, &str); 8] = [
        (&FOLDERID_System, "{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}"),
        (&FOLDERID_SystemX86, "{D65231B0-B2F1-4857-A4CE-A8E7C6EA7D27}"),
        (&FOLDERID_Windows, "{F38BF404-1D43-42F2-9305-67DE0B28FC23}"),
        (&FOLDERID_ProgramFilesX64, "{6D809377-6AF0-444B-8957-A3773F02200E}"),
        (&FOLDERID_ProgramFilesX86, "{7C5A40EF-A0FB-4BFC-874A-C0F2E0B9FA8E}"),
        (&FOLDERID_UserProgramFiles, "{5CD7AEE2-2219-4A67-B85D-6C9CE15660CB}"),
        (&FOLDERID_LocalAppData, "{F1B32785-6FBA-4FCF-9D55-7B8E7F157091}"),
        (&FOLDERID_RoamingAppData, "{3EB685DB-65F9-4CF6-A03A-E3EF65729F3D}"),
    ];
    list.into_iter()
        .filter_map(|(id, guid)| known_path(id).map(|p| (p, guid)))
        .collect()
}

fn known_path(id: &GUID) -> Option<String> {
    unsafe {
        let p = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s.filter(|s| !s.is_empty())
    }
}

/// Looks for a Start Menu shortcut targeting `exe` and returns its AppID if set.
fn start_menu_aumid(exe: &str, deadline: Instant) -> Option<String> {
    if exe.is_empty() || Instant::now() >= deadline {
        return None;
    }
    let mut dirs = Vec::new();
    if let Some(appdata) = std::env::var_os("APPDATA") {
        dirs.push(PathBuf::from(appdata).join(r"Microsoft\Windows\Start Menu\Programs"));
    }
    if let Some(progdata) = std::env::var_os("ProgramData") {
        dirs.push(PathBuf::from(progdata).join(r"Microsoft\Windows\Start Menu\Programs"));
    }
    let mut stack = dirs;
    let mut scanned = 0usize;
    while let Some(dir) = stack.pop() {
        if Instant::now() >= deadline {
            return None;
        }
        let Ok(entries) = std::fs::read_dir(dir) else { continue };
        for entry in entries.flatten() {
            if scanned >= 256 || Instant::now() >= deadline {
                return None;
            }
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            if path.extension().is_some_and(|x| x.eq_ignore_ascii_case("lnk")) {
                scanned += 1;
                let s = path.to_string_lossy();
                if let Some((target, aumid)) = read_lnk_aumid(&s)
                    && target.eq_ignore_ascii_case(exe)
                {
                    return Some(aumid);
                }
            }
        }
    }
    None
}

fn read_lnk_aumid(path: &str) -> Option<(String, String)> {
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        link.cast::<IPersistFile>().ok()?.Load(&HSTRING::from(path), STGM_READ).ok()?;
        let mut buf = [0u16; 1024];
        link.GetPath(&mut buf, std::ptr::null_mut(), 0).ok()?;
        let target = c_wide(&buf);
        if target.is_empty() {
            return None;
        }
        let store: IPropertyStore = link.cast().ok()?;
        let v = store.GetValue(&PKEY_APP_USER_MODEL_ID).ok()?;
        let aumid = v.to_string();
        (!aumid.is_empty()).then_some((target, aumid))
    }
}

/// Parses the `DestList` stream of an `.automaticDestinations-ms` compound file.
/// Supports Version 1 (Windows 7/8) and Version >= 3 (Windows 10/11, including v6).
pub fn parse_dest_list(bytes: &[u8]) -> Option<Vec<DestEntry>> {
    if bytes.len() < 32 {
        return None;
    }
    let version = read_u32(bytes, 0)?;
    let count = read_u32(bytes, 4)? as usize;
    let mut pos = 32usize;
    let mut out = Vec::with_capacity(count.min(256));
    let prefix = if version <= 1 { 112usize } else { 128usize };
    for _ in 0..count {
        if pos + prefix + 2 > bytes.len() {
            break;
        }
        let entry_id = read_u64(bytes, pos + 88)?;
        let access_bits = read_u32(bytes, pos + 96)?;
        let access_count = f32::from_bits(access_bits).max(0.0) as u32;
        let last_access = read_u64(bytes, pos + 100)?;
        let pin_position = read_i32(bytes, pos + 108)?;
        let chars = read_u16(bytes, pos + prefix)? as usize;
        let str_start = pos + prefix + 2;
        let str_end = str_start.checked_add(chars.checked_mul(2)?)?;
        let next = if version <= 1 {
            str_end
        } else {
            let Some(extra) = read_u32(bytes, str_end).map(|n| n as usize) else {
                break;
            };
            let Some(end) = str_end.checked_add(4).and_then(|n| n.checked_add(extra)) else {
                break;
            };
            end
        };
        if next > bytes.len() {
            break;
        }
        let label = utf16_slice(&bytes[str_start..str_end]);
        out.push(DestEntry { entry_id, access_count, last_access, pin_position, label });
        pos = next;
    }
    Some(out)
}

/// Orders `DestList` entries into Pinned (by `pin_position`) and Recent/Frequent.
pub fn split_dest_entries(entries: &[DestEntry]) -> (Vec<&DestEntry>, Vec<&DestEntry>, Vec<&DestEntry>) {
    let mut pinned: Vec<&DestEntry> = entries.iter().filter(|e| e.pin_position >= 0).collect();
    pinned.sort_by_key(|e| e.pin_position);

    let mut recent: Vec<&DestEntry> = entries.iter().filter(|e| e.pin_position < 0).collect();
    recent.sort_by(|a, b| b.last_access.cmp(&a.last_access));

    let mut frequent: Vec<&DestEntry> = entries.iter().filter(|e| e.pin_position < 0).collect();
    frequent.sort_by(|a, b| b.access_count.cmp(&a.access_count).then_with(|| b.last_access.cmp(&a.last_access)));

    (pinned, recent, frequent)
}

/// Returns true when `s` is a raw URI (`slack://...`, `tel:...`, `knownfolder:{...}`)
/// or shell CLSID (`::{...}`) rather than a human-readable display name.
pub fn is_raw_uri(s: &str) -> bool {
    let trimmed = s.trim();
    if trimmed.starts_with("::{") {
        return true;
    }
    if trimmed.contains(char::is_whitespace) {
        return false;
    }
    let Some((scheme, rest)) = trimmed.split_once(':') else {
        return false;
    };
    scheme.len() >= 2
        && !rest.is_empty()
        && scheme.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

/// The items listed so far, so one found in two places shows once.
#[derive(Default)]
struct Seen(HashMap<String, Vec<Option<String>>>);

impl Seen {
    /// Whether `it` isn't listed yet. Two files of the same name in different
    /// folders are two items; where a file isn't known, its name decides.
    fn is_new(&mut self, it: &JumpItem) -> bool {
        let name = match &it.action {
            JumpAction::Uwp { args, .. } if !args.is_empty() => format!("{}|{}", it.label.to_lowercase(), args.to_lowercase()),
            _ => it.label.to_lowercase(),
        };
        let file = it.icon_target.as_ref().map(|t| t.to_lowercase());
        let listed = self.0.entry(name).or_default();
        if listed.iter().any(|l| l.is_none() || file.is_none() || *l == file) {
            return false;
        }
        listed.push(file);
        true
    }
}

/// Combines parsed CustomDestinations categories and Recent/Pinned/Frequent items
/// into the sections Windows shows (Pinned -> Custom/Known -> Tasks), reserving
/// space for Tasks first so Recent/Frequent lists never crowd them out.
pub fn combine_sections(
    custom: Vec<CustomCategory>,
    has_custom_file: bool,
    pinned: Vec<JumpItem>,
    recent: Vec<JumpItem>,
    frequent: Vec<JumpItem>,
) -> JumpList {
    let mut sections: Vec<JumpSection> = Vec::new();
    let mut seen = Seen::default();

    let mut non_task_cats: Vec<(String, Vec<JumpItem>, usize)> = Vec::new();
    let mut tasks_sections = Vec::new();
    let mut had_known = false;
    for cat in custom {
        match cat {
            CustomCategory::Named { title, items } => {
                non_task_cats.push((title.trim().to_string(), items, MAX_CUSTOM_ITEMS));
            }
            CustomCategory::Known(KnownCategory::Recent) => {
                had_known = true;
                non_task_cats.push(("Recent".to_string(), recent.clone(), MAX_KNOWN_ITEMS));
            }
            CustomCategory::Known(KnownCategory::Frequent) => {
                had_known = true;
                non_task_cats.push(("Frequent".to_string(), frequent.clone(), MAX_KNOWN_ITEMS));
            }
            CustomCategory::Tasks(items) => {
                tasks_sections.push(items);
            }
        }
    }

    let task_count: usize = tasks_sections
        .iter()
        .map(|items| items.iter().filter(|it| !it.label.is_empty()).count())
        .sum();
    let non_task_budget = MAX_TOTAL_ITEMS.saturating_sub(task_count.min(MAX_TOTAL_ITEMS));

    let push_section = |out: &mut Vec<JumpSection>, seen: &mut Seen, used: &mut usize, budget: usize, title: String, items: Vec<JumpItem>, limit: usize| {
        if *used >= budget {
            return;
        }
        let mut kept = Vec::new();
        for it in items {
            if *used >= budget || kept.len() >= limit {
                break;
            }
            if it.label.is_empty() {
                continue;
            }
            if seen.is_new(&it) {
                kept.push(it);
                *used += 1;
            }
        }
        if !kept.is_empty() {
            out.push(JumpSection { title, items: kept });
        }
    };

    let mut non_task_used = 0usize;
    if !pinned.is_empty() {
        push_section(&mut sections, &mut seen, &mut non_task_used, non_task_budget, "Pinned".to_string(), pinned, MAX_KNOWN_ITEMS);
    }
    for (title, items, limit) in non_task_cats {
        push_section(&mut sections, &mut seen, &mut non_task_used, non_task_budget, title, items, limit);
    }
    if !has_custom_file && !had_known && !recent.is_empty() {
        push_section(&mut sections, &mut seen, &mut non_task_used, non_task_budget, "Recent".to_string(), recent, MAX_KNOWN_ITEMS);
    }

    let mut total = non_task_used;
    for tasks in tasks_sections {
        push_section(&mut sections, &mut seen, &mut total, MAX_TOTAL_ITEMS, "Tasks".to_string(), tasks, MAX_TOTAL_ITEMS);
    }

    JumpList { sections }
}

fn within_size_cap(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() <= MAX_FILE_BYTES)
}

/// Loads the Jump List for a dock group on right-click with size and time caps.
pub fn load_for_group(win: Option<&TaskWindow>, pin_entry: Option<&str>) -> JumpList {
    let deadline = Instant::now() + LOAD_BUDGET;
    let Some(appdata) = std::env::var_os("APPDATA") else { return JumpList::default() };
    let recent_dir = PathBuf::from(appdata).join(r"Microsoft\Windows\Recent");
    let custom_dir = recent_dir.join("CustomDestinations");
    let auto_dir = recent_dir.join("AutomaticDestinations");

    let exe = win.map(|w| w.exe.as_str()).unwrap_or("");
    let win_aumid = win.and_then(|w| w.aumid.as_deref());
    let folders = known_folder_table();
    let mut candidates = candidate_app_ids(win_aumid, pin_entry, exe, &folders);

    let probe = |cands: &[String]| -> Option<(String, PathBuf, PathBuf)> {
        for id in cands {
            if Instant::now() >= deadline {
                return None;
            }
            let h = appid_hash(id);
            let c = custom_dir.join(format!("{h}.customDestinations-ms"));
            let a = auto_dir.join(format!("{h}.automaticDestinations-ms"));
            if c.is_file() || a.is_file() {
                return Some((id.clone(), c, a));
            }
        }
        None
    };

    let found = probe(&candidates).or_else(|| {
        let aumid = start_menu_aumid(exe, deadline)?;
        if !candidates.iter().any(|c| c.eq_ignore_ascii_case(&aumid)) {
            candidates.push(aumid);
            probe(&candidates)
        } else {
            None
        }
    });

    if Instant::now() >= deadline {
        return JumpList::default();
    }

    let (app_id, custom_path, auto_path) = match found {
        Some(v) => v,
        None => {
            // Even without destination files, query documented IApplicationDocumentLists
            // on the primary candidate AppID in case Windows holds recent items for it.
            let Some(id) = candidates.into_iter().next() else {
                return JumpList::default();
            };
            let recent = query_doc_list(&id, ADLT_RECENT, deadline);
            return combine_sections(Vec::new(), false, Vec::new(), recent, Vec::new());
        }
    };

    let has_custom_file = custom_path.is_file();
    let custom = if has_custom_file && within_size_cap(&custom_path) && Instant::now() < deadline {
        std::fs::read(&custom_path)
            .ok()
            .and_then(|b| parse_custom_destinations_until(&b, deadline))
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    // Prefer documented IApplicationDocumentLists for Recent and Frequent.
    let doc_recent = query_doc_list(&app_id, ADLT_RECENT, deadline);
    let wants_frequent = custom.iter().any(|c| matches!(c, CustomCategory::Known(KnownCategory::Frequent)));
    let doc_frequent = if wants_frequent && Instant::now() < deadline {
        query_doc_list(&app_id, ADLT_FREQUENT, deadline)
    } else {
        Vec::new()
    };

    // Read .automaticDestinations-ms for Pinned items (and fallback Recent/Frequent).
    let (pinned, auto_recent, auto_frequent) = if auto_path.is_file() && within_size_cap(&auto_path) && Instant::now() < deadline {
        let need_recent = doc_recent.is_empty() && !has_custom_file;
        let need_frequent = wants_frequent && doc_frequent.is_empty();
        read_automatic_destinations(&auto_path, need_recent, need_frequent, deadline).unwrap_or_default()
    } else {
        (Vec::new(), Vec::new(), Vec::new())
    };

    let recent = if doc_recent.is_empty() { auto_recent } else { doc_recent };
    let frequent = if doc_frequent.is_empty() { auto_frequent } else { doc_frequent };

    combine_sections(custom, has_custom_file, pinned, recent, frequent)
}

/// Queries Windows' documented `IApplicationDocumentLists` for Recent or Frequent items.
fn query_doc_list(app_id: &str, list_type: APPDOCLISTTYPE, deadline: Instant) -> Vec<JumpItem> {
    if app_id.is_empty() || Instant::now() >= deadline {
        return Vec::new();
    }
    unsafe {
        let Ok(docs) = CoCreateInstance::<_, IApplicationDocumentLists>(&ApplicationDocumentLists, None, CLSCTX_INPROC_SERVER) else {
            return Vec::new();
        };
        if docs.SetAppID(&HSTRING::from(app_id)).is_err() {
            return Vec::new();
        }
        let Ok(arr) = docs.GetList::<IObjectArray>(list_type, (MAX_KNOWN_ITEMS * 2) as u32) else {
            return Vec::new();
        };
        let count = arr.GetCount().unwrap_or(0).min((MAX_KNOWN_ITEMS * 2) as u32);
        let mut out = Vec::with_capacity(count as usize);
        for i in 0..count {
            if Instant::now() >= deadline {
                break;
            }
            if let Ok(item) = arr.GetAt::<IShellItem>(i) {
                if let Some(ji) = item_from_shell_item(&item) {
                    out.push(ji);
                }
            } else if let Ok(link) = arr.GetAt::<IShellLinkW>(i)
                && let Some(bytes) = serialize_shell_link(&link)
                && let Some(ji) = extract_shell_link(&link, None, &bytes)
            {
                out.push(ji);
            }
        }
        out
    }
}

unsafe fn item_from_shell_item(item: &IShellItem) -> Option<JumpItem> {
    let raw = unsafe {
        let p = item.GetDisplayName(SIGDN_NORMALDISPLAY).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s?
    };
    let label = clean_item_label(&raw);
    if label.is_empty() || is_raw_uri(&label) {
        return None;
    }
    let pidl = unsafe {
        let idlist = SHGetIDListFromObject(item).ok()?;
        let bytes = copy_pidl_bytes(idlist);
        CoTaskMemFree(Some(idlist.cast()));
        bytes
    };
    if pidl.is_empty() {
        return None;
    }
    let icon_target = unsafe {
        item.GetDisplayName(SIGDN_FILESYSPATH).ok().and_then(|p| {
            let s = p.to_string().ok();
            CoTaskMemFree(Some(p.0 as *const _));
            s.filter(|s| !s.is_empty())
        })
    };
    Some(JumpItem {
        label,
        icon_location: None,
        icon_target,
        icon_pidl: None,
        action: JumpAction::Pidl(pidl),
    })
}

fn serialize_shell_link(link: &IShellLinkW) -> Option<Vec<u8>> {
    unsafe {
        let stream = SHCreateMemStream(None)?;
        link.cast::<IPersistStream>().ok()?.Save(&stream, false).ok()?;
        stream.Seek(0, STREAM_SEEK_SET, None).ok()?;
        read_stream_all(&stream)
    }
}

/// Parses a `.customDestinations-ms` binary buffer.
pub fn parse_custom_destinations(bytes: &[u8]) -> Option<Vec<CustomCategory>> {
    parse_custom_destinations_until(bytes, Instant::now() + LOAD_BUDGET)
}

fn parse_custom_destinations_until(bytes: &[u8], deadline: Instant) -> Option<Vec<CustomCategory>> {
    if bytes.len() < 12 || bytes.len() as u64 > MAX_FILE_BYTES {
        return None;
    }
    let version = read_u32(bytes, 0)?;
    if version != CUSTOM_VERSION {
        log::debug(&format!("taskbar: unexpected customDestinations version {version}"));
        return None;
    }
    let cat_count = read_u32(bytes, 4)? as usize;
    let mut pos = 12usize;
    let mut out = Vec::with_capacity(cat_count.min(16));
    let shell_link_clsid: [u8; 16] = [0x01, 0x14, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46];

    for _ in 0..cat_count.min(16) {
        if Instant::now() >= deadline {
            break;
        }
        let cat_type = read_u32(bytes, pos)?;
        pos += 4;
        match cat_type {
            0 => {
                // Custom category: u16 char count + UTF-16LE title + u32 item count + items.
                let chars = read_u16(bytes, pos)? as usize;
                pos += 2;
                let str_end = pos.checked_add(chars.checked_mul(2)?)?;
                if str_end > bytes.len() {
                    break;
                }
                let raw_title = utf16_slice(&bytes[pos..str_end]);
                let title = resolve_indirect_string(&raw_title);
                pos = str_end;

                let item_count = read_u32(bytes, pos)? as usize;
                pos += 4;
                let mut items = Vec::new();
                for _ in 0..item_count.min(32) {
                    if Instant::now() >= deadline {
                        return Some(out);
                    }
                    let Some((item, next)) = read_custom_shell_link(bytes, pos, &shell_link_clsid) else {
                        return Some(out);
                    };
                    pos = next;
                    if let Some(it) = item {
                        items.push(it);
                    }
                }
                out.push(CustomCategory::Named { title, items });
            }
            1 => {
                // Known category: 1 = Frequent, 2 = Recent.
                let id = read_u32(bytes, pos)?;
                pos += 4;
                match id {
                    1 => out.push(CustomCategory::Known(KnownCategory::Frequent)),
                    2 => out.push(CustomCategory::Known(KnownCategory::Recent)),
                    _ => {}
                }
            }
            2 => {
                // Tasks: u32 item count + items.
                let item_count = read_u32(bytes, pos)? as usize;
                pos += 4;
                let mut items = Vec::new();
                for _ in 0..item_count.min(32) {
                    if Instant::now() >= deadline {
                        return Some(out);
                    }
                    let Some((item, next)) = read_custom_shell_link(bytes, pos, &shell_link_clsid) else {
                        return Some(out);
                    };
                    pos = next;
                    if let Some(it) = item {
                        items.push(it);
                    }
                }
                out.push(CustomCategory::Tasks(items));
            }
            _ => break,
        }
        // Each category ends with the 0xBABFFBAB footer.
        if read_u32(bytes, pos) == Some(CUSTOM_FOOTER) {
            pos += 4;
        }
    }
    Some(out)
}

fn read_custom_shell_link(bytes: &[u8], pos: usize, shell_link_clsid: &[u8; 16]) -> Option<(Option<JumpItem>, usize)> {
    let clsid_end = pos.checked_add(16)?;
    let clsid = bytes.get(pos..clsid_end)?;
    if clsid != shell_link_clsid {
        return None;
    }
    let rest = bytes.get(clsid_end..)?;
    unsafe {
        let stream: IStream = SHCreateMemStream(Some(rest))?;
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        link.cast::<IPersistStream>().ok()?.Load(&stream).ok()?;
        let mut consumed = 0u64;
        stream.Seek(0, STREAM_SEEK_CUR, Some(&mut consumed)).ok()?;
        let len = consumed as usize;
        let next = clsid_end.checked_add(len)?;
        if len == 0 || next > bytes.len() {
            return None;
        }
        let link_bytes = rest[..len].to_vec();
        Some((extract_shell_link(&link, None, &link_bytes), next))
    }
}

fn read_automatic_destinations(
    path: &Path,
    need_recent: bool,
    need_frequent: bool,
    deadline: Instant,
) -> Option<(Vec<JumpItem>, Vec<JumpItem>, Vec<JumpItem>)> {
    if Instant::now() >= deadline {
        return None;
    }
    unsafe {
        let stg: IStorage = StgOpenStorage(&HSTRING::from(path), None, STGM_READ | STGM_SHARE_DENY_WRITE, None, 0).ok()?;
        let dest_stream = stg.OpenStream(&HSTRING::from("DestList"), None, STGM_READ | STGM_SHARE_EXCLUSIVE, 0).ok()?;
        let dest_bytes = read_stream_all(&dest_stream)?;
        let entries = parse_dest_list(&dest_bytes)?;
        let (pinned_e, recent_e, frequent_e) = split_dest_entries(&entries);

        let load_list = |list: Vec<&DestEntry>, limit: usize| -> Vec<JumpItem> {
            list.into_iter()
                .take_while(|_| Instant::now() < deadline)
                .filter_map(|e| {
                    let name = format!("{:x}", e.entry_id);
                    let stm = stg.OpenStream(&HSTRING::from(&name), None, STGM_READ | STGM_SHARE_EXCLUSIVE, 0).ok()?;
                    let bytes = read_stream_all(&stm)?;
                    let mem = SHCreateMemStream(Some(&bytes))?;
                    let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
                    link.cast::<IPersistStream>().ok()?.Load(&mem).ok()?;
                    extract_shell_link(&link, Some(&e.label), &bytes).filter(|it| !is_raw_uri(&it.label))
                })
                .take(limit)
                .collect()
        };

        let pinned = load_list(pinned_e, MAX_KNOWN_ITEMS);
        let recent = if need_recent { load_list(recent_e, MAX_KNOWN_ITEMS * 2) } else { Vec::new() };
        let frequent = if need_frequent { load_list(frequent_e, MAX_KNOWN_ITEMS * 2) } else { Vec::new() };
        Some((pinned, recent, frequent))
    }
}

unsafe fn read_stream_all(stream: &IStream) -> Option<Vec<u8>> {
    let mut stat = STATSTG::default();
    unsafe { stream.Stat(&mut stat, STATFLAG_NONAME).ok()? };
    let size = usize::try_from(stat.cbSize).ok()?.min(MAX_FILE_BYTES as usize);
    let mut buf = vec![0u8; size];
    let mut read = 0u32;
    let hr = unsafe { stream.Read(buf.as_mut_ptr().cast(), size as u32, Some(&mut read)) };
    if hr.is_err() {
        return None;
    }
    buf.truncate(read as usize);
    Some(buf)
}

unsafe fn extract_shell_link(link: &IShellLinkW, fallback_label: Option<&str>, link_bytes: &[u8]) -> Option<JumpItem> {
    if let Ok(store) = link.cast::<IPropertyStore>()
        && let Ok(sep) = unsafe { store.GetValue(&PKEY_IS_DEST_LIST_SEPARATOR) }
        && unsafe { PropVariantToBoolean(&sep) }.is_ok_and(|b| b.as_bool())
    {
        return None;
    }

    let mut buf = [0u16; 1024];
    let mut target = if unsafe { link.GetPath(&mut buf, std::ptr::null_mut(), 0) }.is_ok() {
        c_wide(&buf)
    } else {
        String::new()
    };

    buf.fill(0);
    let mut args = if unsafe { link.GetArguments(&mut buf) }.is_ok() { c_wide(&buf) } else { String::new() };

    buf.fill(0);
    let desc = if unsafe { link.GetDescription(&mut buf) }.is_ok() { c_wide(&buf) } else { String::new() };

    buf.fill(0);
    let mut icon_idx = 0i32;
    let mut icon_location = if unsafe { link.GetIconLocation(&mut buf, &mut icon_idx) }.is_ok() {
        let p = expand_env(&c_wide(&buf));
        (!p.is_empty()).then_some((p, icon_idx))
    } else {
        None
    };

    let pidl = unsafe {
        match link.GetIDList() {
            Ok(idlist) if !idlist.is_null() => {
                let bytes = copy_pidl_bytes(idlist);
                CoTaskMemFree(Some(idlist.cast()));
                bytes
            }
            _ => Vec::new(),
        }
    };

    let store = link.cast::<IPropertyStore>().ok();
    let prop = |key: &PROPERTYKEY| -> String {
        store
            .as_ref()
            .and_then(|s| unsafe { s.GetValue(key) }.ok())
            .map(|v| prop_string(&v))
            .unwrap_or_default()
    };

    let title_prop = prop(&PKEY_TITLE);
    let aumid = {
        let id = prop(&PKEY_APP_USER_MODEL_ID);
        if id.contains('!') { id } else { String::new() }
    };
    if !aumid.is_empty() {
        target.clear();
        if args.is_empty() {
            let ctx = prop(&PKEY_ACTIVATION_CONTEXT);
            args = if !ctx.is_empty() { ctx } else { prop(&PKEY_LINK_ARGUMENTS) };
        }
        if icon_location.is_none() {
            let logo = prop(&PKEY_DEST_LIST_LOGO_URI);
            if let Some(resolved) = resolve_uwp_logo(&logo, &aumid) {
                icon_location = Some((resolved, 0));
            }
        }
    }

    let pidl_name = (!pidl.is_empty() && aumid.is_empty()).then(|| pidl_display_name(&pidl)).flatten();
    let usable_fallback = fallback_label.filter(|s| !is_raw_uri(s)).unwrap_or("");

    let label = [
        title_prop.as_str(),
        desc.as_str(),
        pidl_name.as_deref().unwrap_or(""),
        usable_fallback,
    ]
    .into_iter()
    .find(|s| !s.trim().is_empty())
    .map(resolve_indirect_string)
    .map(|s| clean_item_label(&s))
    .filter(|s| !s.is_empty() && !is_raw_uri(s))
    .or_else(|| {
        Path::new(&target)
            .file_name()
            .and_then(|n| n.to_str())
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty() && !is_raw_uri(s))
    })
    .unwrap_or_default();

    if label.is_empty() {
        return None;
    }

    let (action, icon_pidl) = if !aumid.is_empty() {
        (JumpAction::Uwp { aumid, args }, None)
    } else if !link_bytes.is_empty() {
        (JumpAction::ShellLink(link_bytes.to_vec()), (!pidl.is_empty()).then_some(pidl))
    } else if !pidl.is_empty() {
        (JumpAction::Pidl(pidl), None)
    } else {
        return None;
    };

    Some(JumpItem {
        label,
        icon_location,
        icon_target: (!target.is_empty()).then_some(target),
        icon_pidl,
        action,
    })
}

unsafe fn copy_pidl_bytes(idlist: *const ITEMIDLIST) -> Vec<u8> {
    if idlist.is_null() {
        return Vec::new();
    }
    let sz = unsafe { ILGetSize(Some(idlist)) } as usize;
    if sz > 0 && sz <= 64 * 1024 {
        unsafe { std::slice::from_raw_parts(idlist.cast::<u8>(), sz) }.to_vec()
    } else {
        Vec::new()
    }
}

/// Resolves a serialized PIDL (such as a `knownfolder:` item) to its shell display name.
fn pidl_display_name(pidl: &[u8]) -> Option<String> {
    let mut buf = vec![0u16; pidl.len() / 2 + 2];
    unsafe {
        std::ptr::copy_nonoverlapping(pidl.as_ptr(), buf.as_mut_ptr().cast::<u8>(), pidl.len());
        let item: IShellItem = SHCreateItemFromIDList(buf.as_ptr().cast::<ITEMIDLIST>()).ok()?;
        let p = item.GetDisplayName(SIGDN_NORMALDISPLAY).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s.filter(|s| !s.trim().is_empty() && !is_raw_uri(s))
    }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((h << 4) | l);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_string())
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Resolves `ms-appdata:///local/...`, `roaming`, or `temp` to a local file path.
pub fn resolve_ms_appdata(uri: &str, local_app_data: &str, family: &str) -> Option<PathBuf> {
    if local_app_data.is_empty() || family.is_empty() {
        return None;
    }
    let lower = uri.to_ascii_lowercase();
    let rest = lower
        .strip_prefix("ms-appdata:///")
        .map(|_| &uri["ms-appdata:///".len()..])?;
    let (bucket, rel) = rest.split_once('/')?;
    let folder = match bucket.to_ascii_lowercase().as_str() {
        "local" => "LocalState",
        "roaming" => "RoamingState",
        "temp" => "TempState",
        _ => return None,
    };
    let clean_rel = percent_decode(rel).replace('/', "\\");
    if !stays_inside(&clean_rel) {
        return None;
    }
    Some(PathBuf::from(local_app_data).join("Packages").join(family).join(folder).join(clean_rel))
}

/// Extracts the package-relative path from an `ms-appx:///...` or `ms-appx://<host>/...` URI.
pub fn ms_appx_rel(uri: &str) -> Option<String> {
    let lower = uri.to_ascii_lowercase();
    let rest = lower.strip_prefix("ms-appx://").map(|_| &uri["ms-appx://".len()..])?;
    let rel = if let Some(after) = rest.strip_prefix('/') {
        after
    } else {
        rest.split_once('/')?.1
    };
    let clean = percent_decode(rel.trim_start_matches('/')).replace('/', "\\");
    stays_inside(&clean).then_some(clean)
}

/// Whether `rel`, put after a folder, names something in that folder: joining
/// a path with a drive or a leading `\` would replace the folder instead.
fn stays_inside(rel: &str) -> bool {
    !rel.is_empty() && !rel.contains("..") && !rel.contains(':') && !rel.starts_with('\\')
}

/// Whether `path` is on one of this PC's own drives. One on the network can
/// take seconds to answer, and the dock would stand still meanwhile.
fn on_this_pc(path: &str) -> bool {
    let mut c = path.chars();
    let (Some(d), Some(':')) = (c.next().filter(char::is_ascii_alphabetic), c.next()) else {
        return !path.starts_with(['\\', '/']);
    };
    const DRIVE_REMOTE: u32 = 4;
    unsafe { GetDriveTypeW(&HSTRING::from(format!("{d}:\\"))) != DRIVE_REMOTE }
}

/// Generates MRT scale/targetsize asset candidates for a package image path.
pub fn scaled_asset_candidates(path: &Path) -> Vec<PathBuf> {
    let mut out = vec![path.to_path_buf()];
    let Some(parent) = path.parent() else { return out };
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else { return out };
    let Some(ext) = path.extension().and_then(|s| s.to_str()) else { return out };
    for suffix in [
        "scale-200",
        "scale-150",
        "scale-125",
        "scale-100",
        "scale-400",
        "targetsize-24",
        "targetsize-32",
        "targetsize-16",
    ] {
        out.push(parent.join(format!("{stem}.{suffix}.{ext}")));
    }
    out
}

fn package_install_dir(family: &str) -> Option<PathBuf> {
    unsafe {
        let fam = HSTRING::from(family);
        let mut count = 0u32;
        let mut buf_len = 0u32;
        if GetPackagesByPackageFamily(&fam, &mut count, None, &mut buf_len, None) != ERROR_INSUFFICIENT_BUFFER
            || count == 0
            || buf_len == 0
        {
            return None;
        }
        let mut ptrs = vec![PWSTR::null(); count as usize];
        let mut buf = vec![0u16; buf_len as usize];
        if GetPackagesByPackageFamily(&fam, &mut count, Some(ptrs.as_mut_ptr()), &mut buf_len, Some(PWSTR(buf.as_mut_ptr())))
            != ERROR_SUCCESS
            || count == 0
        {
            return None;
        }
        let full = PCWSTR(ptrs[0].0);
        let mut plen = 0u32;
        if GetPackagePathByFullName(full, &mut plen, None) != ERROR_INSUFFICIENT_BUFFER || plen == 0 {
            return None;
        }
        let mut pbuf = vec![0u16; plen as usize];
        if GetPackagePathByFullName(full, &mut plen, Some(PWSTR(pbuf.as_mut_ptr()))) != ERROR_SUCCESS {
            return None;
        }
        let s = c_wide(&pbuf);
        (!s.is_empty()).then(|| PathBuf::from(s))
    }
}

fn resolve_uwp_logo(uri: &str, aumid: &str) -> Option<String> {
    let trimmed = uri.trim();
    if trimmed.is_empty() {
        return None;
    }
    let family = aumid.split('!').next()?;
    let base = if trimmed.to_ascii_lowercase().starts_with("ms-appdata:") {
        let local = std::env::var("LOCALAPPDATA").ok()?;
        resolve_ms_appdata(trimmed, &local, family)?
    } else if trimmed.to_ascii_lowercase().starts_with("ms-appx:") {
        let rel = ms_appx_rel(trimmed)?;
        let root = package_install_dir(family)?;
        root.join(rel)
    } else {
        PathBuf::from(expand_env(trimmed))
    };
    scaled_asset_candidates(&base)
        .into_iter()
        .find(|p| p.is_file())
        .map(|p| p.to_string_lossy().into_owned())
}

/// Shows only the file or folder name when a Jump List label is a full Windows path.
pub fn clean_item_label(raw: &str) -> String {
    let trimmed = raw.trim();
    let b = trimmed.as_bytes();
    let drive_path = b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/');
    let unc_path = trimmed.starts_with(r"\\");
    if (drive_path || unc_path)
        && let Some(name) = Path::new(trimmed).file_name().and_then(|n| n.to_str()).filter(|s| !s.is_empty())
    {
        return name.to_string();
    }
    trimmed.to_string()
}

fn prop_string(v: &PROPVARIANT) -> String {
    v.to_string()
}

pub(super) fn resolve_indirect_string(s: &str) -> String {
    let trimmed = s.trim();
    if !trimmed.starts_with('@') {
        return trimmed.to_string();
    }
    let mut buf = [0u16; 512];
    let ok = unsafe { SHLoadIndirectString(&HSTRING::from(trimmed), &mut buf, None) }.is_ok();
    if ok {
        let out = c_wide(&buf);
        if !out.is_empty() {
            return out;
        }
    }
    trimmed.to_string()
}

pub(super) fn expand_env(s: &str) -> String {
    if !s.contains('%') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        if let Some(end) = after.find('%') {
            let name = &after[..end];
            if !name.is_empty()
                && let Ok(val) = std::env::var(name)
            {
                out.push_str(&val);
                rest = &after[end + 1..];
                continue;
            }
        }
        out.push('%');
        rest = after;
    }
    out.push_str(rest);
    out
}

/// Launches a Jump List item through its serialized `IShellLinkW`, shell PIDL,
/// or packaged UWP app activation manager — never by passing raw command lines.
pub fn launch_item(action: &JumpAction) -> bool {
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
        match action {
            JumpAction::Uwp { aumid, args } => {
                if let Ok(mgr) = CoCreateInstance::<_, IApplicationActivationManager>(&ApplicationActivationManager, None, CLSCTX_LOCAL_SERVER) {
                    return mgr.ActivateApplication(&HSTRING::from(aumid), &HSTRING::from(args), AO_NONE).is_ok();
                }
                false
            }
            JumpAction::Pidl(pidl) => invoke_pidl(pidl),
            JumpAction::ShellLink(bytes) => invoke_shell_link(bytes),
        }
    }
}

unsafe fn invoke_pidl(pidl: &[u8]) -> bool {
    if pidl.is_empty() {
        return false;
    }
    let mut buf = vec![0u16; pidl.len() / 2 + 2];
    unsafe { std::ptr::copy_nonoverlapping(pidl.as_ptr(), buf.as_mut_ptr().cast::<u8>(), pidl.len()) };
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_INVOKEIDLIST | SEE_MASK_FLAG_NO_UI,
        lpIDList: buf.as_mut_ptr().cast(),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe { ShellExecuteExW(&mut info) }.is_ok()
}

unsafe fn invoke_shell_link(bytes: &[u8]) -> bool {
    unsafe {
        let Some(stream) = SHCreateMemStream(Some(bytes)) else { return false };
        let Ok(link) = CoCreateInstance::<_, IShellLinkW>(&ShellLink, None, CLSCTX_INPROC_SERVER) else {
            return false;
        };
        if link.cast::<IPersistStream>().and_then(|p| p.Load(&stream)).is_err() {
            return false;
        }
        let Ok(cm) = link.cast::<IContextMenu>() else {
            return false;
        };
        let Ok(hmenu) = CreatePopupMenu() else {
            return false;
        };
        let ok = if cm.QueryContextMenu(hmenu, 0, 1, 0x7FFF, CMF_DEFAULTONLY).is_ok() {
            let def = GetMenuDefaultItem(hmenu, 0, GET_MENU_DEFAULT_ITEM_FLAGS(0));
            let cmd = if def != u32::MAX && def >= 1 { def - 1 } else { 0 };
            let info = CMINVOKECOMMANDINFO {
                cbSize: size_of::<CMINVOKECOMMANDINFO>() as u32,
                fMask: SEE_MASK_FLAG_NO_UI,
                lpVerb: PCSTR(cmd as usize as *const u8),
                nShow: SW_SHOWNORMAL.0,
                ..Default::default()
            };
            cm.InvokeCommand(&info).is_ok()
        } else {
            false
        };
        let _ = DestroyMenu(hmenu);
        ok
    }
}

/// Loads a `px`-sized bitmap icon for a Jump List item, returning `None` if unavailable
/// so the caller can fall back to the app's own icon instead of a blank page icon.
pub fn load_item_icon(dev: &RenderDevice, item: &JumpItem, px: i32) -> Option<ID2D1Bitmap1> {
    let icon_path = item.icon_location.as_ref().map(|(p, _)| p);
    if icon_path.into_iter().chain(&item.icon_target).any(|p| !on_this_pc(p)) {
        return None;
    }
    if let Some((path, index)) = &item.icon_location {
        let ext = Path::new(path).extension().and_then(|e| e.to_str()).unwrap_or("");
        if matches!(ext.to_ascii_lowercase().as_str(), "png" | "jpg" | "jpeg" | "webp" | "bmp") {
            return icons::image_file_bitmap(dev, path, px).ok();
        }
        return icon_from_location(dev, path, *index, px);
    }
    if matches!(item.action, JumpAction::Uwp { .. }) {
        return None;
    }
    if let Some(target) = &item.icon_target
        && Path::new(target).exists()
    {
        if let Ok(bmp) = icons::shell_icon(dev, target, px) {
            return Some(bmp);
        }
        if let Some(bmp) = icon_from_shell_file(dev, target, px) {
            return Some(bmp);
        }
    }
    let pidl_for_icon = item.icon_pidl.as_deref().or_else(|| match &item.action {
        JumpAction::Pidl(p) => Some(p.as_slice()),
        _ => None,
    });
    if let Some(pidl) = pidl_for_icon {
        if let Ok(bmp) = icons::pidl_icon(dev, pidl, px) {
            return Some(bmp);
        }
        if let Some(bmp) = icon_from_pidl(dev, pidl, px) {
            return Some(bmp);
        }
    }
    None
}

fn icon_from_location(dev: &RenderDevice, path: &str, index: i32, px: i32) -> Option<ID2D1Bitmap1> {
    unsafe {
        let mut large = HICON::default();
        let mut small = HICON::default();
        let want_large = px > 20;
        let got = ExtractIconExW(
            &HSTRING::from(path),
            index,
            want_large.then_some(&mut large),
            (!want_large).then_some(&mut small),
            1,
        );
        let hicon = if want_large { large } else { small };
        if got == 0 || got == u32::MAX || hicon.is_invalid() {
            if !large.is_invalid() {
                let _ = DestroyIcon(large);
            }
            if !small.is_invalid() {
                let _ = DestroyIcon(small);
            }
            return None;
        }
        let bmp = icons::hicon_bitmap(dev, hicon, px).ok();
        let _ = DestroyIcon(hicon);
        bmp
    }
}

fn icon_from_shell_file(dev: &RenderDevice, target: &str, px: i32) -> Option<ID2D1Bitmap1> {
    unsafe {
        let mut info = SHFILEINFOW::default();
        let size_flag = if px > 20 { SHGFI_LARGEICON } else { SHGFI_SMALLICON };
        let ok = SHGetFileInfoW(
            &HSTRING::from(target),
            FILE_FLAGS_AND_ATTRIBUTES(0),
            Some(&mut info),
            size_of::<SHFILEINFOW>() as u32,
            SHGFI_ICON | size_flag,
        );
        if ok == 0 || info.hIcon.is_invalid() {
            return None;
        }
        let bmp = icons::hicon_bitmap(dev, info.hIcon, px).ok();
        let _ = DestroyIcon(info.hIcon);
        bmp
    }
}

fn icon_from_pidl(dev: &RenderDevice, pidl: &[u8], px: i32) -> Option<ID2D1Bitmap1> {
    unsafe {
        let mut buf = vec![0u16; pidl.len() / 2 + 2];
        std::ptr::copy_nonoverlapping(pidl.as_ptr(), buf.as_mut_ptr().cast::<u8>(), pidl.len());
        let mut info = SHFILEINFOW::default();
        let size_flag = if px > 20 { SHGFI_LARGEICON } else { SHGFI_SMALLICON };
        let ok = SHGetFileInfoW(
            PCWSTR(buf.as_ptr()),
            FILE_FLAGS_AND_ATTRIBUTES(0),
            Some(&mut info),
            size_of::<SHFILEINFOW>() as u32,
            SHGFI_PIDL | SHGFI_ICON | size_flag,
        );
        if ok == 0 || info.hIcon.is_invalid() {
            return None;
        }
        let bmp = icons::hicon_bitmap(dev, info.hIcon, px).ok();
        let _ = DestroyIcon(info.hIcon);
        bmp
    }
}

fn read_u16(b: &[u8], at: usize) -> Option<u16> {
    let s = b.get(at..at + 2)?;
    Some(u16::from_le_bytes([s[0], s[1]]))
}

fn read_u32(b: &[u8], at: usize) -> Option<u32> {
    let s = b.get(at..at + 4)?;
    Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn read_i32(b: &[u8], at: usize) -> Option<i32> {
    let s = b.get(at..at + 4)?;
    Some(i32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn read_u64(b: &[u8], at: usize) -> Option<u64> {
    let s = b.get(at..at + 8)?;
    Some(u64::from_le_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]]))
}

fn utf16_slice(b: &[u8]) -> String {
    let units: Vec<u16> = b.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
    let end = units.iter().position(|&u| u == 0).unwrap_or(units.len());
    String::from_utf16_lossy(&units[..end])
}

fn c_wide(buf: &[u16]) -> String {
    let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..n])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_item(label: &str, args: &str) -> JumpItem {
        JumpItem {
            label: label.to_string(),
            icon_location: None,
            icon_target: None,
            icon_pidl: None,
            action: JumpAction::Uwp { aumid: "App!Id".to_string(), args: args.to_string() },
        }
    }

    #[test]
    fn appid_hash_matches_windows_jump_list_file_names() {
        assert_eq!(appid_hash("Microsoft.Windows.Explorer"), "f01b4d95cf55d32a");
        assert_eq!(appid_hash("microsoft.windows.explorer"), "f01b4d95cf55d32a");
        assert_eq!(appid_hash("Chrome"), "5d696d521de238c3");
        assert_eq!(appid_hash("308046B0AF4A39CB"), "6824f4a902c78fbd");
        // Windows omits leading zeros in Jump List filenames when the top nibble is 0.
        let short = (0..1000).map(|n| format!("app{n}")).find(|s| appid_hash(s).len() < 16).expect("has <16 hex hash");
        let h = appid_hash(&short);
        assert!(h.len() < 16 && !h.starts_with('0'), "unexpected hash: {h}");
    }

    #[test]
    fn known_folder_normalization_picks_the_longest_matching_prefix() {
        let folders = vec![
            (r"C:\Windows".to_string(), "{F38BF404-1D43-42F2-9305-67DE0B28FC23}"),
            (r"C:\Windows\System32".to_string(), "{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}"),
            (r"C:\Program Files".to_string(), "{6D809377-6AF0-444B-8957-A3773F02200E}"),
        ];
        assert_eq!(
            normalize_known_folder(r"c:\windows\system32\notepad.exe", &folders),
            Some(r"{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\notepad.exe".to_string())
        );
        assert_eq!(
            normalize_known_folder(r"C:\Program Files\App\app.exe", &folders),
            Some(r"{6D809377-6AF0-444B-8957-A3773F02200E}\App\app.exe".to_string())
        );
        assert_eq!(normalize_known_folder(r"D:\Tools\tool.exe", &folders), None);
    }

    #[test]
    fn candidate_app_ids_prefer_aumid_and_explorer_id_without_duplicates() {
        let folders = vec![(r"C:\Windows".to_string(), "{F38BF404-1D43-42F2-9305-67DE0B28FC23}")];
        assert_eq!(
            candidate_app_ids(Some("MyApp.Id"), Some("shell:AppsFolder\\MyApp.Id"), r"C:\Apps\my.exe", &folders),
            vec!["MyApp.Id", r"C:\Apps\my.exe"]
        );
        assert_eq!(
            candidate_app_ids(None, None, r"C:\Windows\explorer.exe", &folders),
            vec![
                "Microsoft.Windows.Explorer",
                r"{F38BF404-1D43-42F2-9305-67DE0B28FC23}\explorer.exe",
                r"C:\Windows\explorer.exe",
            ]
        );
        assert_eq!(
            candidate_app_ids(Some("MSTeams_8wekyb3d8bbwe!MSTeams.Work"), None, "", &folders),
            vec!["MSTeams_8wekyb3d8bbwe!MSTeams.Work", "MSTeams_8wekyb3d8bbwe!MSTeams"]
        );
    }

    #[test]
    fn dest_list_v6_parses_pinned_and_recent_entries_and_handles_truncation() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&6u32.to_le_bytes());
        buf.extend_from_slice(&2u32.to_le_bytes());
        buf.extend_from_slice(&1u32.to_le_bytes());
        buf.extend_from_slice(&[0u8; 20]);

        let push_entry = |out: &mut Vec<u8>, id: u64, access: f32, time: u64, pin: i32, name: &str| {
            let start = out.len();
            out.resize(start + 130, 0);
            out[start + 88..start + 96].copy_from_slice(&id.to_le_bytes());
            out[start + 96..start + 100].copy_from_slice(&access.to_bits().to_le_bytes());
            out[start + 100..start + 108].copy_from_slice(&time.to_le_bytes());
            out[start + 108..start + 112].copy_from_slice(&pin.to_le_bytes());
            let units: Vec<u16> = name.encode_utf16().collect();
            out[start + 128..start + 130].copy_from_slice(&(units.len() as u16).to_le_bytes());
            for u in units {
                out.extend_from_slice(&u.to_le_bytes());
            }
            out.extend_from_slice(&0u32.to_le_bytes());
        };

        push_entry(&mut buf, 0x10, 2.0, 100, -1, r"C:\Docs\recent.txt");
        push_entry(&mut buf, 0x20, 5.0, 50, 0, r"C:\Docs\pinned.txt");

        let parsed = parse_dest_list(&buf).expect("valid dest list");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].entry_id, 0x10);
        assert_eq!(parsed[0].pin_position, -1);
        assert_eq!(parsed[0].label, r"C:\Docs\recent.txt");
        assert_eq!(parsed[1].entry_id, 0x20);
        assert_eq!(parsed[1].pin_position, 0);

        let (pinned, recent, frequent) = split_dest_entries(&parsed);
        assert_eq!(pinned.len(), 1);
        assert_eq!(pinned[0].entry_id, 0x20);
        assert_eq!(recent[0].entry_id, 0x10);
        assert_eq!(frequent[0].entry_id, 0x10);

        assert!(parse_dest_list(&[1, 2, 3]).is_none());
    }

    #[test]
    fn dest_list_v3_skips_extra_property_block_for_web_documents() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&6u32.to_le_bytes());
        buf.extend_from_slice(&2u32.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&[0u8; 20]);

        let push_entry = |out: &mut Vec<u8>, id: u64, name: &str, extra_len: u32| {
            let start = out.len();
            out.resize(start + 130, 0);
            out[start + 88..start + 96].copy_from_slice(&id.to_le_bytes());
            out[start + 108..start + 112].copy_from_slice(&(-1i32).to_le_bytes());
            let units: Vec<u16> = name.encode_utf16().collect();
            out[start + 128..start + 130].copy_from_slice(&(units.len() as u16).to_le_bytes());
            for u in units {
                out.extend_from_slice(&u.to_le_bytes());
            }
            out.extend_from_slice(&extra_len.to_le_bytes());
            out.resize(out.len() + extra_len as usize, 0xAB);
        };

        push_entry(&mut buf, 0x11, "https://contoso.sharepoint.com/doc.docx", 24);
        push_entry(&mut buf, 0x22, r"C:\Docs\after.docx", 0);

        let parsed = parse_dest_list(&buf).expect("valid dest list with extra property block");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].entry_id, 0x11);
        assert_eq!(parsed[1].entry_id, 0x22);
        assert_eq!(parsed[1].label, r"C:\Docs\after.docx");
    }

    #[test]
    fn files_of_one_name_in_two_folders_are_both_listed() {
        let file = |target: Option<&str>| JumpItem {
            label: "index.html".into(),
            icon_location: None,
            icon_target: target.map(Into::into),
            icon_pidl: None,
            action: JumpAction::Pidl(vec![1]),
        };
        let recent = vec![file(Some("C:\\a\\index.html")), file(Some("C:\\b\\index.html")), file(Some("c:\\A\\index.html")), file(None)];
        let list = combine_sections(Vec::new(), false, Vec::new(), recent, Vec::new());
        assert_eq!(list.sections[0].items.len(), 2);
    }

    #[test]
    fn a_package_path_never_leaves_its_folder() {
        assert!(stays_inside("Assets\\logo.png"));
        for bad in ["", "..\\x.png", "C:\\x.png", "\\\\host\\share\\x.png", "\\x.png"] {
            assert!(!stays_inside(bad), "{bad}");
        }
        assert_eq!(ms_appx_rel("ms-appx:///C:/x.png"), None);
        assert_eq!(resolve_ms_appdata("ms-appdata:///local///host/x.png", "C:\\L", "fam"), None);
    }

    #[test]
    fn network_paths_are_not_waited_for() {
        assert!(!on_this_pc("\\\\server\\share\\a.docx") && !on_this_pc("//server/a"));
        assert!(on_this_pc("C:\\Windows\\explorer.exe") && on_this_pc("shell32.dll"));
    }

    #[test]
    fn custom_destinations_known_category_splices_and_deduplicates() {
        let custom = vec![
            CustomCategory::Known(KnownCategory::Recent),
            CustomCategory::Tasks(vec![test_item("New private window", "-private-window")]),
        ];
        let pinned = vec![test_item("Pinned file", "a.txt")];
        let recent = vec![test_item("Pinned file", "a.txt"), test_item("Other file", "b.txt")];
        let list = combine_sections(custom, true, pinned, recent, Vec::new());
        assert_eq!(list.sections.len(), 3);
        assert_eq!(list.sections[0].title, "Pinned");
        assert_eq!(list.sections[1].title, "Recent");
        assert_eq!(list.sections[1].items.len(), 1);
        assert_eq!(list.sections[1].items[0].label, "Other file");
        assert_eq!(list.sections[2].title, "Tasks");
    }

    #[test]
    fn tasks_are_preserved_even_when_recent_items_exceed_the_budget() {
        let recent: Vec<JumpItem> = (0..12).map(|i| test_item(&format!("Doc {i}"), &format!("{i}.txt"))).collect();
        let tasks = vec![
            test_item("New tab", "-new-tab"),
            test_item("New window", "-new-window"),
            test_item("Private", "-private-window"),
        ];
        let custom = vec![CustomCategory::Known(KnownCategory::Recent), CustomCategory::Tasks(tasks)];
        let list = combine_sections(custom, true, Vec::new(), recent, Vec::new());
        assert_eq!(list.sections.len(), 2);
        assert_eq!(list.sections[0].title, "Recent");
        assert_eq!(list.sections[1].title, "Tasks");
        assert_eq!(list.sections[1].items.len(), 3);
        let total: usize = list.sections.iter().map(|s| s.items.len()).sum();
        assert!(total <= MAX_TOTAL_ITEMS);
    }

    #[test]
    fn custom_destinations_hides_automatic_recent_unless_requested() {
        let recent = vec![test_item("Recent item", "")];
        let tasks = vec![test_item("Open task", "t")];
        let with_custom = combine_sections(vec![CustomCategory::Tasks(tasks)], true, Vec::new(), recent.clone(), Vec::new());
        assert_eq!(with_custom.sections.len(), 1);
        assert_eq!(with_custom.sections[0].title, "Tasks");

        let auto_only = combine_sections(Vec::new(), false, Vec::new(), recent, Vec::new());
        assert_eq!(auto_only.sections.len(), 1);
        assert_eq!(auto_only.sections[0].title, "Recent");
    }

    #[test]
    fn headerless_custom_category_keeps_empty_title_and_custom_items() {
        let presence: Vec<JumpItem> = (0..8).map(|i| test_item(&format!("Status {i}"), &format!("--status-{i}"))).collect();
        let up_next = vec![test_item("Meeting", "meet")];
        let tasks = vec![test_item("New chat", "chat"), test_item("Settings", "settings")];
        let custom = vec![
            CustomCategory::Named { title: " ".into(), items: presence },
            CustomCategory::Named { title: "Up next".into(), items: up_next },
            CustomCategory::Named { title: "Tasks".into(), items: tasks },
        ];
        let list = combine_sections(custom, true, Vec::new(), Vec::new(), Vec::new());
        assert_eq!(list.sections.len(), 3);
        assert_eq!(list.sections[0].title, "");
        assert_eq!(list.sections[0].items.len(), 8);
        assert_eq!(list.sections[1].title, "Up next");
        assert_eq!(list.sections[1].items.len(), 1);
        assert_eq!(list.sections[2].title, "Tasks");
        assert_eq!(list.sections[2].items.len(), 2);
    }

    #[test]
    fn raw_protocol_uris_are_recognized_and_filtered() {
        assert!(is_raw_uri("slack://channel/?id=C12345"));
        assert!(is_raw_uri("https://example.com/path"));
        assert!(is_raw_uri("tel:4442727"));
        assert!(is_raw_uri("ms-settings:display"));
        assert!(is_raw_uri("knownfolder:{754AC886-DF64-4CBA-86B5-F7FBF4FBCEF5}"));
        assert!(is_raw_uri("::{20D04FE0-3AEA-1069-A2D8-08002B30309D}"));
        assert!(!is_raw_uri("Open new window"));
        assert!(!is_raw_uri("Meeting 15:30"));
        assert!(!is_raw_uri(r"C:\Docs\notes.txt"));
        assert!(!is_raw_uri("http: not a scheme slash"));
    }

    #[test]
    fn path_labels_are_shortened_to_their_file_or_folder_name() {
        assert_eq!(clean_item_label(r"C:\Users\name\Desktop\sv.xml"), "sv.xml");
        assert_eq!(clean_item_label(r"C:\Projects\MyFolder\"), "MyFolder");
        assert_eq!(clean_item_label(r"\\server\share\notes.txt"), "notes.txt");
        assert_eq!(clean_item_label(r"C:\"), r"C:\");
        assert_eq!(clean_item_label("Open new private window"), "Open new private window");
    }

    #[test]
    fn uwp_logo_uris_resolve_and_expand_scale_variants() {
        assert_eq!(
            resolve_ms_appdata("ms-appdata:///local/JumpList/New%20Chat.png", r"C:\Local", "Pkg_abc"),
            Some(PathBuf::from(r"C:\Local\Packages\Pkg_abc\LocalState\JumpList\New Chat.png"))
        );
        assert_eq!(resolve_ms_appdata("ms-appdata:///local/../secret.png", r"C:\Local", "Pkg_abc"), None);
        assert_eq!(ms_appx_rel("ms-appx:///Design/Assets/NewCall.png"), Some(r"Design\Assets\NewCall.png".to_string()));
        assert_eq!(ms_appx_rel("ms-appx://host/Assets/NewCall.png"), Some(r"Assets\NewCall.png".to_string()));
        let cands = scaled_asset_candidates(Path::new(r"C:\Pkg\NewCall.png"));
        assert_eq!(cands[0], PathBuf::from(r"C:\Pkg\NewCall.png"));
        assert_eq!(cands[1], PathBuf::from(r"C:\Pkg\NewCall.scale-200.png"));
    }

    #[test]
    fn custom_destinations_parses_known_category_and_rejects_bad_version_or_oversized() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&2u32.to_le_bytes()); // version
        bytes.extend_from_slice(&1u32.to_le_bytes()); // 1 category
        bytes.extend_from_slice(&0u32.to_le_bytes()); // reserved
        bytes.extend_from_slice(&1u32.to_le_bytes()); // cat_type: Known
        bytes.extend_from_slice(&2u32.to_le_bytes()); // Recent
        bytes.extend_from_slice(&CUSTOM_FOOTER.to_le_bytes());
        assert_eq!(parse_custom_destinations(&bytes), Some(vec![CustomCategory::Known(KnownCategory::Recent)]));

        bytes[0] = 99;
        assert_eq!(parse_custom_destinations(&bytes), None);

        let oversized = vec![0u8; MAX_FILE_BYTES as usize + 1];
        assert_eq!(parse_custom_destinations(&oversized), None);
    }

    /// Live check on this PC (run with --ignored): verifies IApplicationDocumentLists,
    /// Explorer, Firefox, and WhatsApp Jump Lists without printing personal paths or titles.
    #[test]
    #[ignore]
    fn live_windows_jump_lists_parse_cleanly() {
        use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        let deadline = Instant::now() + Duration::from_secs(2);
        let doc_exp_recent = query_doc_list("Microsoft.Windows.Explorer", ADLT_RECENT, deadline).len();
        let doc_exp_freq = query_doc_list("Microsoft.Windows.Explorer", ADLT_FREQUENT, deadline).len();
        println!("IApplicationDocumentLists explorer: recent={doc_exp_recent}, frequent={doc_exp_freq}");

        let explorer_win = TaskWindow {
            hwnd: 1,
            title: String::new(),
            aumid: Some("Microsoft.Windows.Explorer".into()),
            exe: r"C:\Windows\explorer.exe".into(),
        };
        let jl = load_for_group(Some(&explorer_win), None);
        let exp_items: usize = jl.sections.iter().map(|s| s.items.len()).sum();
        println!("explorer: sections={}, items={}", jl.sections.len(), exp_items);
        assert!(exp_items > 0, "Explorer should have Jump List items");

        let ff_win = TaskWindow {
            hwnd: 2,
            title: String::new(),
            aumid: Some("308046B0AF4A39CB".into()),
            exe: String::new(),
        };
        let ff = load_for_group(Some(&ff_win), None);
        let ff_items: usize = ff.sections.iter().map(|s| s.items.len()).sum();
        println!("firefox: sections={}, items={}", ff.sections.len(), ff_items);

        let wa_win = TaskWindow {
            hwnd: 3,
            title: String::new(),
            aumid: Some("5319275A.WhatsAppDesktop_cv1g1gvanyjgm!App".into()),
            exe: String::new(),
        };
        let wa = load_for_group(Some(&wa_win), None);
        let wa_items: Vec<&JumpItem> = wa.sections.iter().flat_map(|s| s.items.iter()).collect();
        let wa_uwp = wa_items.iter().filter(|it| matches!(it.action, JumpAction::Uwp { .. })).count();
        let wa_icons = wa_items.iter().filter(|it| it.icon_location.is_some()).count();
        println!("whatsapp: sections={}, items={}, uwp={}, icons={}", wa.sections.len(), wa_items.len(), wa_uwp, wa_icons);

        let teams_win = TaskWindow {
            hwnd: 4,
            title: String::new(),
            aumid: Some("MSTeams_8wekyb3d8bbwe!MSTeams.Work".into()),
            exe: String::new(),
        };
        let teams = load_for_group(Some(&teams_win), None);
        let teams_items: usize = teams.sections.iter().map(|s| s.items.len()).sum();
        println!("teams: sections={}, items={}", teams.sections.len(), teams_items);
    }

    /// Audits every Jump List file on this PC (run with --ignored): counts only,
    /// never prints personal titles or paths.
    #[test]
    #[ignore]
    fn live_all_jump_lists_have_clean_labels() {
        use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        let Some(appdata) = std::env::var_os("APPDATA") else { return };
        let recent = PathBuf::from(appdata).join(r"Microsoft\Windows\Recent");
        let custom_dir = recent.join("CustomDestinations");
        let auto_dir = recent.join("AutomaticDestinations");

        let mut hashes = std::collections::HashSet::<String>::new();
        for (dir, ext) in [(&custom_dir, ".customDestinations-ms"), (&auto_dir, ".automaticDestinations-ms")] {
            if let Ok(entries) = std::fs::read_dir(dir) {
                for e in entries.flatten() {
                    if let Some(name) = e.file_name().to_str()
                        && let Some(h) = name.strip_suffix(ext)
                    {
                        hashes.insert(h.to_string());
                    }
                }
            }
        }

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut total_items = 0usize;
        let mut bad_uri = 0usize;
        let mut bad_path = 0usize;
        for h in &hashes {
            let c = custom_dir.join(format!("{h}.customDestinations-ms"));
            let a = auto_dir.join(format!("{h}.automaticDestinations-ms"));
            let has_custom = c.is_file();
            let custom = if has_custom && within_size_cap(&c) {
                std::fs::read(&c).ok().and_then(|b| parse_custom_destinations(&b)).unwrap_or_default()
            } else {
                Vec::new()
            };
            let (pinned, rec, freq) = if a.is_file() && within_size_cap(&a) {
                read_automatic_destinations(&a, true, true, deadline).unwrap_or_default()
            } else {
                (Vec::new(), Vec::new(), Vec::new())
            };
            let jl = combine_sections(custom, has_custom, pinned, rec, freq);
            for sec in jl.sections {
                for it in sec.items {
                    total_items += 1;
                    if is_raw_uri(&it.label) {
                        bad_uri += 1;
                    }
                    let b = it.label.as_bytes();
                    let drive = b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/');
                    if drive || it.label.starts_with(r"\\") {
                        bad_path += 1;
                    }
                }
            }
        }
        println!("audited {} apps, {} total items: bad_uri={}, bad_path={}", hashes.len(), total_items, bad_uri, bad_path);
        assert_eq!(bad_uri, 0, "no raw URIs or knownfolder/CLSID labels");
        assert_eq!(bad_path, 0, "no full filesystem paths in labels");
    }
}
