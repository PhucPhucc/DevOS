use std::{mem::size_of, path::PathBuf, ptr};

use windows::{
    Win32::{
        Foundation::{
            ERROR_CANCELLED, FreeLibrary, HMODULE, HWND, RPC_E_CHANGED_MODE, S_FALSE, S_OK,
        },
        System::{
            Com::{
                CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
                CoTaskMemFree, CoUninitialize,
            },
            LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW},
        },
        UI::{
            Controls::{
                TASKDIALOG_BUTTON, TASKDIALOGCONFIG, TASKDIALOGCONFIG_0, TD_INFORMATION_ICON,
                TD_WARNING_ICON, TDCBF_CANCEL_BUTTON, TDCBF_CLOSE_BUTTON,
                TDF_ALLOW_DIALOG_CANCELLATION, TDF_EXPANDED_BY_DEFAULT, TDF_SIZE_TO_CONTENT,
            },
            Shell::{
                FOS_DONTADDTORECENT, FOS_FORCEFILESYSTEM, FOS_NOCHANGEDIR, FOS_PATHMUSTEXIST,
                FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog, IShellItem,
                SHCreateItemFromParsingName, SIGDN_FILESYSPATH,
            },
            WindowsAndMessaging::{IDCANCEL, IDYES, IsWindow},
        },
    },
    core::{BOOL, HRESULT, PCWSTR, s, w},
};

type TaskDialogIndirectFn =
    unsafe extern "system" fn(*const TASKDIALOGCONFIG, *mut i32, *mut i32, *mut BOOL) -> HRESULT;

#[derive(Debug)]
pub(crate) enum DialogError {
    Unavailable,
}

struct ComStaGuard {
    should_uninit: bool,
}

impl ComStaGuard {
    fn init() -> Result<Self, DialogError> {
        // SAFETY: Standard COM apartment initialization on the UI thread.
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if hr == S_OK || hr == S_FALSE {
            Ok(Self {
                should_uninit: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self {
                should_uninit: false,
            })
        } else {
            Err(DialogError::Unavailable)
        }
    }
}

impl Drop for ComStaGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            // SAFETY: Balances a successful `CoInitializeEx` on the same thread.
            unsafe { CoUninitialize() };
        }
    }
}

fn wide_null(text: &str) -> Result<Vec<u16>, DialogError> {
    if text.contains('\0') {
        return Err(DialogError::Unavailable);
    }
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    wide.push(0);
    Ok(wide)
}

fn is_valid_owner_hwnd(owner: HWND) -> bool {
    if owner.0.is_null() || (owner.0 as isize) == isize::MIN {
        return false;
    }
    // SAFETY: `IsWindow` safely inspects whether `owner` refers to a live Win32 window.
    unsafe { IsWindow(Some(owner)) }.as_bool()
}

pub(crate) fn pick_folder(
    owner: HWND,
    title: &str,
    ok_label: &str,
    initial_path: Option<&str>,
) -> Result<Option<PathBuf>, DialogError> {
    if !is_valid_owner_hwnd(owner) {
        return Err(DialogError::Unavailable);
    }
    let _com = ComStaGuard::init()?;
    let title_wide = wide_null(title)?;
    let ok_wide = wide_null(ok_label)?;

    // SAFETY: COM is initialized on this thread and all string pointers remain valid for the calls.
    unsafe {
        let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)
            .map_err(|_| DialogError::Unavailable)?;

        let options = dialog.GetOptions().map_err(|_| DialogError::Unavailable)?;
        dialog
            .SetOptions(
                options
                    | FOS_PICKFOLDERS
                    | FOS_FORCEFILESYSTEM
                    | FOS_NOCHANGEDIR
                    | FOS_PATHMUSTEXIST
                    | FOS_DONTADDTORECENT,
            )
            .map_err(|_| DialogError::Unavailable)?;
        dialog
            .SetTitle(PCWSTR(title_wide.as_ptr()))
            .map_err(|_| DialogError::Unavailable)?;
        dialog
            .SetOkButtonLabel(PCWSTR(ok_wide.as_ptr()))
            .map_err(|_| DialogError::Unavailable)?;

        if let Some(initial) = initial_path
            && let Ok(initial_wide) = wide_null(initial)
            && let Ok(folder) = SHCreateItemFromParsingName::<PCWSTR, _, IShellItem>(
                PCWSTR(initial_wide.as_ptr()),
                None,
            )
        {
            let _ = dialog.SetFolder(&folder);
        }

        match dialog.Show(Some(owner)) {
            Ok(()) => {}
            Err(err) if err.code() == ERROR_CANCELLED.to_hresult() => return Ok(None),
            Err(_) => return Err(DialogError::Unavailable),
        }

        let item = dialog.GetResult().map_err(|_| DialogError::Unavailable)?;
        let display_name = item
            .GetDisplayName(SIGDN_FILESYSPATH)
            .map_err(|_| DialogError::Unavailable)?;
        let converted = display_name
            .to_string()
            .map_err(|_| DialogError::Unavailable);
        CoTaskMemFree(Some(display_name.0.cast()));
        Ok(Some(PathBuf::from(converted?)))
    }
}

fn run_task_dialog(config: &TASKDIALOGCONFIG) -> Result<i32, DialogError> {
    let mut pressed = IDCANCEL.0;
    // Resolve `TaskDialogIndirect` dynamically from the process's active WinSxS `comctl32.dll` v6
    // (loaded via Tauri's embedded manifest in `devos.exe`), avoiding static IAT loader crashes
    // in unit-test harnesses without an embedded Common Controls v6 manifest and failing closed
    // whenever v6 is unavailable.
    // SAFETY: `GetModuleHandleW` / `LoadLibraryW` / `GetProcAddress` follow standard Win32 lookup
    // semantics; `config` and all referenced UTF-16 buffers live for the duration of the call.
    unsafe {
        let (module, should_free): (HMODULE, bool) = match GetModuleHandleW(w!("comctl32.dll")) {
            Ok(existing) => (existing, false),
            Err(_) => {
                let loaded =
                    LoadLibraryW(w!("comctl32.dll")).map_err(|_| DialogError::Unavailable)?;
                (loaded, true)
            }
        };
        let proc = GetProcAddress(module, s!("TaskDialogIndirect"));
        let call_result = match proc {
            Some(func) => {
                let task_dialog_indirect: TaskDialogIndirectFn = std::mem::transmute(func);
                let hr =
                    task_dialog_indirect(config, &mut pressed, ptr::null_mut(), ptr::null_mut());
                if hr.is_ok() {
                    Ok(pressed)
                } else {
                    Err(DialogError::Unavailable)
                }
            }
            None => Err(DialogError::Unavailable),
        };
        if should_free {
            let _ = FreeLibrary(module);
        }
        call_result
    }
}

pub(crate) fn confirm_warning(
    owner: HWND,
    title: &str,
    instruction: &str,
    content: &str,
    confirm_label: &str,
) -> Result<bool, DialogError> {
    confirm_dialog(owner, title, instruction, content, confirm_label, true)
}

pub(crate) fn confirm_dialog(
    owner: HWND,
    title: &str,
    instruction: &str,
    content: &str,
    confirm_label: &str,
    is_warning: bool,
) -> Result<bool, DialogError> {
    if !is_valid_owner_hwnd(owner) {
        return Err(DialogError::Unavailable);
    }
    let title_wide = wide_null(title)?;
    let instruction_wide = wide_null(instruction)?;
    let content_wide = wide_null(content)?;
    let confirm_wide = wide_null(confirm_label)?;

    let buttons = [TASKDIALOG_BUTTON {
        nButtonID: IDYES.0,
        pszButtonText: PCWSTR(confirm_wide.as_ptr()),
    }];

    let main_icon = if is_warning {
        TD_WARNING_ICON
    } else {
        TD_INFORMATION_ICON
    };

    // Plain-text only: `TDF_ENABLE_HYPERLINKS` is intentionally NOT set so untrusted
    // paths/names can never render clickable links, and the safe default button is Cancel.
    let config = TASKDIALOGCONFIG {
        cbSize: size_of::<TASKDIALOGCONFIG>() as u32,
        hwndParent: owner,
        dwFlags: TDF_ALLOW_DIALOG_CANCELLATION,
        dwCommonButtons: TDCBF_CANCEL_BUTTON,
        pszWindowTitle: PCWSTR(title_wide.as_ptr()),
        Anonymous1: TASKDIALOGCONFIG_0 {
            pszMainIcon: main_icon,
        },
        pszMainInstruction: PCWSTR(instruction_wide.as_ptr()),
        pszContent: PCWSTR(content_wide.as_ptr()),
        cButtons: buttons.len() as u32,
        pButtons: buttons.as_ptr(),
        nDefaultButton: IDCANCEL.0,
        ..Default::default()
    };

    Ok(run_task_dialog(&config)? == IDYES.0)
}

pub(crate) fn confirm_service_approval(
    owner: HWND,
    title: &str,
    instruction: &str,
    content: &str,
    expanded_script: Option<&str>,
) -> Result<bool, DialogError> {
    if !is_valid_owner_hwnd(owner) {
        return Err(DialogError::Unavailable);
    }
    let title_wide = wide_null(title)?;
    let instruction_wide = wide_null(instruction)?;
    let content_wide = wide_null(content)?;
    let confirm_wide = wide_null("Approve & save")?;
    let expanded_wide = expanded_script.map(wide_null).transpose()?;
    let hide_wide = wide_null("Hide manifest script")?;
    let show_wide = wide_null("Show manifest script")?;

    let buttons = [TASKDIALOG_BUTTON {
        nButtonID: IDYES.0,
        pszButtonText: PCWSTR(confirm_wide.as_ptr()),
    }];

    let mut flags = TDF_ALLOW_DIALOG_CANCELLATION;
    if expanded_wide.is_some() {
        flags |= TDF_EXPANDED_BY_DEFAULT | TDF_SIZE_TO_CONTENT;
    }

    // Plain-text only: `TDF_ENABLE_HYPERLINKS` is NEVER enabled, default button is Cancel.
    let mut config = TASKDIALOGCONFIG {
        cbSize: size_of::<TASKDIALOGCONFIG>() as u32,
        hwndParent: owner,
        dwFlags: flags,
        dwCommonButtons: TDCBF_CANCEL_BUTTON,
        pszWindowTitle: PCWSTR(title_wide.as_ptr()),
        Anonymous1: TASKDIALOGCONFIG_0 {
            pszMainIcon: TD_INFORMATION_ICON,
        },
        pszMainInstruction: PCWSTR(instruction_wide.as_ptr()),
        pszContent: PCWSTR(content_wide.as_ptr()),
        cButtons: buttons.len() as u32,
        pButtons: buttons.as_ptr(),
        nDefaultButton: IDCANCEL.0,
        ..Default::default()
    };
    if let Some(ref script_wide) = expanded_wide {
        config.pszExpandedInformation = PCWSTR(script_wide.as_ptr());
        config.pszExpandedControlText = PCWSTR(hide_wide.as_ptr());
        config.pszCollapsedControlText = PCWSTR(show_wide.as_ptr());
    }

    Ok(run_task_dialog(&config)? == IDYES.0)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ClosePromptChoice {
    StopAndQuit,
    LeaveRunningAndQuit,
    Cancel,
}

pub(crate) fn prompt_close_running_services(
    owner: HWND,
    description: &str,
) -> Result<ClosePromptChoice, DialogError> {
    const STOP_AND_QUIT_ID: i32 = 1001;
    const LEAVE_RUNNING_ID: i32 = 1002;

    if !is_valid_owner_hwnd(owner) {
        return Err(DialogError::Unavailable);
    }
    let title_wide = wide_null("Running services")?;
    let instruction_wide = wide_null("Stop running services before quitting?")?;
    let content_wide = wide_null(description)?;
    let stop_wide = wide_null("Stop services & quit")?;
    let leave_wide = wide_null("Leave running & quit")?;

    let buttons = [
        TASKDIALOG_BUTTON {
            nButtonID: STOP_AND_QUIT_ID,
            pszButtonText: PCWSTR(stop_wide.as_ptr()),
        },
        TASKDIALOG_BUTTON {
            nButtonID: LEAVE_RUNNING_ID,
            pszButtonText: PCWSTR(leave_wide.as_ptr()),
        },
    ];

    let config = TASKDIALOGCONFIG {
        cbSize: size_of::<TASKDIALOGCONFIG>() as u32,
        hwndParent: owner,
        dwFlags: TDF_ALLOW_DIALOG_CANCELLATION,
        dwCommonButtons: TDCBF_CANCEL_BUTTON,
        pszWindowTitle: PCWSTR(title_wide.as_ptr()),
        Anonymous1: TASKDIALOGCONFIG_0 {
            pszMainIcon: TD_WARNING_ICON,
        },
        pszMainInstruction: PCWSTR(instruction_wide.as_ptr()),
        pszContent: PCWSTR(content_wide.as_ptr()),
        cButtons: buttons.len() as u32,
        pButtons: buttons.as_ptr(),
        nDefaultButton: IDCANCEL.0,
        ..Default::default()
    };

    match run_task_dialog(&config)? {
        STOP_AND_QUIT_ID => Ok(ClosePromptChoice::StopAndQuit),
        LEAVE_RUNNING_ID => Ok(ClosePromptChoice::LeaveRunningAndQuit),
        _ => Ok(ClosePromptChoice::Cancel),
    }
}

pub(crate) fn prompt_close_running_profile(owner: HWND) -> Result<bool, DialogError> {
    if !is_valid_owner_hwnd(owner) {
        return Err(DialogError::Unavailable);
    }
    let title_wide = wide_null("Profile running")?;
    let instruction_wide = wide_null("Cancel this profile before quitting?")?;
    let content_wide = wide_null(
        "The current step may finish and earlier changes will stay applied. DevOS will skip remaining steps.",
    )?;
    let keep_open_wide = wide_null("Keep app open")?;
    let cancel_quit_wide = wide_null("Cancel profile and continue quitting")?;

    let buttons = [
        TASKDIALOG_BUTTON {
            nButtonID: IDCANCEL.0,
            pszButtonText: PCWSTR(keep_open_wide.as_ptr()),
        },
        TASKDIALOG_BUTTON {
            nButtonID: IDYES.0,
            pszButtonText: PCWSTR(cancel_quit_wide.as_ptr()),
        },
    ];

    // Plain-text only: `TDF_ENABLE_HYPERLINKS` is NEVER enabled; default button is `Keep app open` (`IDCANCEL`).
    let config = TASKDIALOGCONFIG {
        cbSize: size_of::<TASKDIALOGCONFIG>() as u32,
        hwndParent: owner,
        dwFlags: TDF_ALLOW_DIALOG_CANCELLATION,
        pszWindowTitle: PCWSTR(title_wide.as_ptr()),
        Anonymous1: TASKDIALOGCONFIG_0 {
            pszMainIcon: TD_WARNING_ICON,
        },
        pszMainInstruction: PCWSTR(instruction_wide.as_ptr()),
        pszContent: PCWSTR(content_wide.as_ptr()),
        cButtons: buttons.len() as u32,
        pButtons: buttons.as_ptr(),
        nDefaultButton: IDCANCEL.0,
        ..Default::default()
    };

    Ok(run_task_dialog(&config)? == IDYES.0)
}

pub(crate) fn show_warning_alert(
    owner: HWND,
    title: &str,
    instruction: &str,
    content: &str,
) -> Result<(), DialogError> {
    if !is_valid_owner_hwnd(owner) {
        return Err(DialogError::Unavailable);
    }
    let title_wide = wide_null(title)?;
    let instruction_wide = wide_null(instruction)?;
    let content_wide = wide_null(content)?;

    let config = TASKDIALOGCONFIG {
        cbSize: size_of::<TASKDIALOGCONFIG>() as u32,
        hwndParent: owner,
        dwFlags: TDF_ALLOW_DIALOG_CANCELLATION,
        dwCommonButtons: TDCBF_CLOSE_BUTTON,
        pszWindowTitle: PCWSTR(title_wide.as_ptr()),
        Anonymous1: TASKDIALOGCONFIG_0 {
            pszMainIcon: TD_WARNING_ICON,
        },
        pszMainInstruction: PCWSTR(instruction_wide.as_ptr()),
        pszContent: PCWSTR(content_wide.as_ptr()),
        ..Default::default()
    };

    let _ = run_task_dialog(&config)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dialogs_fail_closed_without_owner_window_or_with_nul_text() {
        let mock_sentinel = HWND(isize::MIN as *mut core::ffi::c_void);
        assert!(pick_folder(HWND::default(), "Register", "Register", None).is_err());
        assert!(pick_folder(mock_sentinel, "Register", "Register", None).is_err());
        assert!(confirm_warning(HWND::default(), "Remove", "Remove?", "Body", "Remove").is_err());
        assert!(confirm_warning(mock_sentinel, "Remove", "Remove?", "Body", "Remove").is_err());
        assert!(
            confirm_dialog(HWND::default(), "End", "End?", "Body", "End process", false).is_err()
        );
        assert!(
            confirm_dialog(mock_sentinel, "End", "End?", "Body", "End process", false).is_err()
        );
        assert!(
            confirm_service_approval(
                HWND::default(),
                "Approve",
                "Approve?",
                "Body",
                Some("scripts.dev"),
            )
            .is_err()
        );
        assert!(
            confirm_service_approval(
                mock_sentinel,
                "Approve",
                "Approve?",
                "Body",
                Some("scripts.dev"),
            )
            .is_err()
        );
        assert!(prompt_close_running_services(HWND::default(), "Active runs: 1").is_err());
        assert!(prompt_close_running_services(mock_sentinel, "Active runs: 1").is_err());
        assert!(prompt_close_running_profile(HWND::default()).is_err());
        assert!(prompt_close_running_profile(mock_sentinel).is_err());
        assert!(show_warning_alert(HWND::default(), "Title", "Instr", "Body").is_err());
        assert!(show_warning_alert(mock_sentinel, "Title", "Instr", "Body").is_err());
        assert!(wide_null("bad\0title").is_err());
    }
}
