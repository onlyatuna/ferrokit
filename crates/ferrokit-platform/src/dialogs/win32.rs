// SPDX-License-Identifier: MIT OR Apache-2.0
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{RPC_E_CHANGED_MODE, S_FALSE, S_OK};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoCreateInstance,
    CoInitializeEx, CoTaskMemFree, CoUninitialize, IBindCtx,
};
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::{
    FOS_ALLOWMULTISELECT, FOS_FORCEFILESYSTEM, FOS_OVERWRITEPROMPT, FOS_PATHMUSTEXIST,
    FOS_PICKFOLDERS, FileOpenDialog, FileSaveDialog, IFileDialog, IFileOpenDialog, IFileSaveDialog,
    IShellItem, SHCreateItemFromParsingName, SIGDN_FILESYSPATH,
};
use windows::core::{PCWSTR, PWSTR};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    IDOK, IDYES, MB_DEFBUTTON2, MB_ICONERROR, MB_ICONINFORMATION, MB_ICONQUESTION, MB_ICONWARNING,
    MB_OK, MB_OKCANCEL, MB_YESNO, MessageBoxW,
};

use crate::dialogs::{DialogIcon, FileFilter, MessageBoxButtons, MessageBoxResult};

struct ComGuard {
    should_uninitialize: bool,
}

impl ComGuard {
    fn initialize() -> Option<Self> {
        // SAFETY: `CoInitializeEx` initializes COM on the current thread with STA + no DDE.
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
        if hr == S_OK || hr == S_FALSE {
            Some(Self {
                should_uninitialize: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            Some(Self {
                should_uninitialize: false,
            })
        } else {
            None
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninitialize {
            // SAFETY: Matches a successful `CoInitializeEx` (`S_OK` / `S_FALSE`) on this thread.
            unsafe { CoUninitialize() };
        }
    }
}

struct CoTaskMemGuard(PWSTR);

impl Drop for CoTaskMemGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Pointer was allocated by COM (`IShellItem::GetDisplayName`).
            unsafe { CoTaskMemFree(Some(self.0.0.cast())) };
        }
    }
}

fn to_wide(s: &str) -> Vec<u16> {
    s.chars()
        .filter(|&c| c != '\0')
        .flat_map(|c| {
            let mut buf = [0u16; 2];
            c.encode_utf16(&mut buf).to_vec()
        })
        .chain(std::iter::once(0))
        .collect()
}

fn pwstr_to_path(pwstr: PWSTR) -> Option<PathBuf> {
    if pwstr.is_null() {
        return None;
    }
    let mut len = 0usize;
    // SAFETY: `pwstr` is a NUL-terminated UTF-16 buffer returned by `IShellItem::GetDisplayName`.
    while unsafe { *pwstr.0.add(len) } != 0 {
        len += 1;
    }
    // SAFETY: `len` stops at the terminating NUL within the COM-allocated buffer.
    let slice = unsafe { std::slice::from_raw_parts(pwstr.0, len) };
    Some(PathBuf::from(OsString::from_wide(slice)))
}

fn shell_item_to_path(item: &IShellItem) -> Option<PathBuf> {
    // SAFETY: `SIGDN_FILESYSPATH` allocates a NUL-terminated UTF-16 path via `CoTaskMemAlloc`.
    let raw = unsafe { item.GetDisplayName(SIGDN_FILESYSPATH) }.ok()?;
    let _guard = CoTaskMemGuard(raw);
    pwstr_to_path(raw)
}

fn build_filter_spec_strings(filter: &FileFilter) -> Option<(Vec<u16>, Vec<u16>)> {
    let patterns: Vec<&str> = filter
        .patterns
        .iter()
        .map(|p| p.trim())
        .filter(|p| !p.is_empty())
        .collect();
    if patterns.is_empty() {
        return None;
    }
    let name = if filter.description.trim().is_empty() {
        "Files"
    } else {
        filter.description.trim()
    };
    let spec = patterns.join(";");
    Some((to_wide(name), to_wide(&spec)))
}

fn split_initial_path(initial_path: &str) -> (Option<PathBuf>, Option<String>) {
    let trimmed = initial_path.trim();
    if trimmed.is_empty() {
        return (None, None);
    }
    let path = Path::new(trimmed);
    if path.is_dir() || trimmed.ends_with('\\') || trimmed.ends_with('/') {
        return (Some(path.to_path_buf()), None);
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf);
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .map(ToOwned::to_owned);
    (parent, file_name)
}

fn configure_dialog(
    dialog: &IFileDialog,
    title: &str,
    initial_path: &str,
    filter: Option<&FileFilter>,
    extra_flags: windows::Win32::UI::Shell::FILEOPENDIALOGOPTIONS,
) {
    // SAFETY: `dialog` is a valid COM `IFileDialog` instance on the current STA thread.
    unsafe {
        if let Ok(opts) = dialog.GetOptions() {
            let _ = dialog.SetOptions(opts | FOS_FORCEFILESYSTEM | extra_flags);
        }
        if !title.is_empty() {
            let title_w = to_wide(title);
            let _ = dialog.SetTitle(PCWSTR(title_w.as_ptr()));
        }
        let (dir, file_name) = split_initial_path(initial_path);
        if let Some(dir_path) = dir {
            let dir_w = to_wide(&dir_path.to_string_lossy());
            if let Ok(item) = SHCreateItemFromParsingName::<PCWSTR, Option<&IBindCtx>, IShellItem>(
                PCWSTR(dir_w.as_ptr()),
                None,
            ) {
                let _ = dialog.SetFolder(&item);
            }
        }
        if let Some(name) = file_name {
            let name_w = to_wide(&name);
            let _ = dialog.SetFileName(PCWSTR(name_w.as_ptr()));
        }
        if let Some((name_w, spec_w)) = filter.and_then(build_filter_spec_strings) {
            let specs = [COMDLG_FILTERSPEC {
                pszName: PCWSTR(name_w.as_ptr()),
                pszSpec: PCWSTR(spec_w.as_ptr()),
            }];
            let _ = dialog.SetFileTypes(&specs);
        }
    }
}

fn message_box_flags(icon: DialogIcon, buttons: MessageBoxButtons) -> u32 {
    let icon_flag = match icon {
        DialogIcon::Info => MB_ICONINFORMATION,
        DialogIcon::Warning => MB_ICONWARNING,
        DialogIcon::Error => MB_ICONERROR,
        DialogIcon::Question => MB_ICONQUESTION,
    };
    let button_flag = match buttons {
        MessageBoxButtons::Ok => MB_OK,
        MessageBoxButtons::OkCancel => MB_OKCANCEL,
        MessageBoxButtons::YesNo => MB_YESNO | MB_DEFBUTTON2,
    };
    icon_flag | button_flag
}

fn map_message_box_result(buttons: MessageBoxButtons, code: i32) -> MessageBoxResult {
    match buttons {
        MessageBoxButtons::Ok => MessageBoxResult::Ok,
        MessageBoxButtons::OkCancel => {
            if code == IDOK {
                MessageBoxResult::Ok
            } else {
                MessageBoxResult::Cancel
            }
        }
        MessageBoxButtons::YesNo => {
            if code == IDYES {
                MessageBoxResult::Yes
            } else {
                MessageBoxResult::No
            }
        }
    }
}

pub(super) fn message_box(
    title: &str,
    message: &str,
    icon: DialogIcon,
    buttons: MessageBoxButtons,
) -> MessageBoxResult {
    let title_w = to_wide(title);
    let message_w = to_wide(message);
    let flags = message_box_flags(icon, buttons);
    // SAFETY: Both `message_w` and `title_w` are NUL-terminated UTF-16 buffers valid for the call.
    let code = unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            message_w.as_ptr(),
            title_w.as_ptr(),
            flags,
        )
    };
    map_message_box_result(buttons, code)
}

pub(super) fn open_file(
    title: &str,
    initial_path: &str,
    filter: Option<&FileFilter>,
) -> Option<PathBuf> {
    let _com = ComGuard::initialize()?;
    // SAFETY: Creating the standard `FileOpenDialog` COM object on an STA-initialized thread.
    let dialog: IFileOpenDialog =
        unsafe { CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER) }.ok()?;
    configure_dialog(&dialog, title, initial_path, filter, FOS_PATHMUSTEXIST);
    // SAFETY: `Show(None)` displays the modal dialog and blocks until user action.
    unsafe { dialog.Show(None) }.ok()?;
    // SAFETY: `GetResult` retrieves the selected shell item after `Show` succeeds.
    let item = unsafe { dialog.GetResult() }.ok()?;
    shell_item_to_path(&item)
}

pub(super) fn open_files(
    title: &str,
    initial_path: &str,
    filter: Option<&FileFilter>,
) -> Option<Vec<PathBuf>> {
    let _com = ComGuard::initialize()?;
    // SAFETY: Creating the standard `FileOpenDialog` COM object on an STA-initialized thread.
    let dialog: IFileOpenDialog =
        unsafe { CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER) }.ok()?;
    configure_dialog(
        &dialog,
        title,
        initial_path,
        filter,
        FOS_PATHMUSTEXIST | FOS_ALLOWMULTISELECT,
    );
    // SAFETY: `Show(None)` displays the modal dialog and blocks until user action.
    unsafe { dialog.Show(None) }.ok()?;
    // SAFETY: `GetResults` retrieves the selected shell item array after `Show` succeeds.
    let items = unsafe { dialog.GetResults() }.ok()?;
    // SAFETY: `GetCount` returns the number of selected items in `items`.
    let count = unsafe { items.GetCount() }.ok()?;
    let mut paths = Vec::with_capacity(count as usize);
    for idx in 0..count {
        // SAFETY: `idx < count` is within bounds of `items`.
        if let Ok(item) = unsafe { items.GetItemAt(idx) }
            && let Some(path) = shell_item_to_path(&item)
        {
            paths.push(path);
        }
    }
    if paths.is_empty() { None } else { Some(paths) }
}

pub(super) fn save_file(
    title: &str,
    initial_path: &str,
    filter: Option<&FileFilter>,
) -> Option<PathBuf> {
    let _com = ComGuard::initialize()?;
    // SAFETY: Creating the standard `FileSaveDialog` COM object on an STA-initialized thread.
    let dialog: IFileSaveDialog =
        unsafe { CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER) }.ok()?;
    configure_dialog(&dialog, title, initial_path, filter, FOS_OVERWRITEPROMPT);
    // SAFETY: `Show(None)` displays the modal dialog and blocks until user action.
    unsafe { dialog.Show(None) }.ok()?;
    // SAFETY: `GetResult` retrieves the chosen shell item after `Show` succeeds.
    let item = unsafe { dialog.GetResult() }.ok()?;
    shell_item_to_path(&item)
}

pub(super) fn select_folder(title: &str, initial_path: &str) -> Option<PathBuf> {
    let _com = ComGuard::initialize()?;
    // SAFETY: Creating the standard `FileOpenDialog` COM object on an STA-initialized thread.
    let dialog: IFileOpenDialog =
        unsafe { CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER) }.ok()?;
    configure_dialog(
        &dialog,
        title,
        initial_path,
        None,
        FOS_PICKFOLDERS | FOS_PATHMUSTEXIST,
    );
    // SAFETY: `Show(None)` displays the modal dialog and blocks until user action.
    unsafe { dialog.Show(None) }.ok()?;
    // SAFETY: `GetResult` retrieves the selected folder item after `Show` succeeds.
    let item = unsafe { dialog.GetResult() }.ok()?;
    shell_item_to_path(&item)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::IDCANCEL;

    #[test]
    fn to_wide_strips_embedded_nul_and_terminates() {
        assert_eq!(to_wide("a\0b"), vec![b'a' as u16, b'b' as u16, 0]);
        assert_eq!(to_wide(""), vec![0]);
    }

    #[test]
    fn build_filter_spec_joins_patterns_and_defaults_description() {
        let filter = FileFilter {
            patterns: vec!["*.png".into(), " *.jpg ".into(), "".into()],
            description: "Images".into(),
        };
        let (name_w, spec_w) = build_filter_spec_strings(&filter).expect("non-empty filter");
        assert_eq!(name_w, to_wide("Images"));
        assert_eq!(spec_w, to_wide("*.png;*.jpg"));

        let empty = FileFilter {
            patterns: vec!["".into()],
            description: "".into(),
        };
        assert!(build_filter_spec_strings(&empty).is_none());
    }

    #[test]
    fn split_initial_path_separates_dir_and_file_name() {
        assert_eq!(split_initial_path("   "), (None, None));
        assert_eq!(
            split_initial_path(r"C:\tmp\"),
            (Some(PathBuf::from(r"C:\tmp\")), None)
        );
        assert_eq!(
            split_initial_path(r"C:\tmp\report.txt"),
            (Some(PathBuf::from(r"C:\tmp")), Some("report.txt".into()))
        );
        assert_eq!(
            split_initial_path("report.txt"),
            (None, Some("report.txt".into()))
        );
    }

    #[test]
    fn message_box_flags_and_result_mapping_match_win32_semantics() {
        assert_eq!(
            message_box_flags(DialogIcon::Question, MessageBoxButtons::YesNo),
            MB_ICONQUESTION | MB_YESNO | MB_DEFBUTTON2
        );
        assert_eq!(
            map_message_box_result(MessageBoxButtons::Ok, IDCANCEL),
            MessageBoxResult::Ok
        );
        assert_eq!(
            map_message_box_result(MessageBoxButtons::OkCancel, IDOK),
            MessageBoxResult::Ok
        );
        assert_eq!(
            map_message_box_result(MessageBoxButtons::OkCancel, IDCANCEL),
            MessageBoxResult::Cancel
        );
        assert_eq!(
            map_message_box_result(MessageBoxButtons::YesNo, IDYES),
            MessageBoxResult::Yes
        );
        assert_eq!(
            map_message_box_result(MessageBoxButtons::YesNo, IDCANCEL),
            MessageBoxResult::No
        );
    }
}
