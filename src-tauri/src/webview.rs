use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

#[cfg(target_os = "linux")]
use gtk::{
    ButtonsType, MessageDialog, MessageType, ResponseType,
    prelude::{DialogExt, GtkWindowExt, MessageDialogExt, ObjectExt, WidgetExt},
};
use tauri::{
    App, Manager, Runtime, Url, WebviewWindowBuilder, WindowEvent, async_runtime,
    webview::{NewWindowResponse, PageLoadEvent},
};

#[cfg(target_os = "linux")]
use crate::linux::dotfiles::DotfileWriteGate;
#[cfg(windows)]
use crate::linux::niri_visibility::NiriVisibility;
use crate::{
    commands::ProfileRunner,
    listeners::Listeners,
    metrics::{Metrics, session::SystemMonitorSession},
    services::ServiceSupervisor,
};

pub(crate) const MAIN_WEBVIEW: &str = "main";
const MAIN_WINDOW_LOAD_TIMEOUT: Duration = Duration::from_millis(2500);
#[cfg(windows)]
const WINDOWS_VISIBILITY_POLL_INTERVAL: Duration = Duration::from_millis(500);

#[cfg(windows)]
fn is_hwnd_cloaked_or_iconic(hwnd: windows::Win32::Foundation::HWND) -> bool {
    use std::mem::size_of;
    use windows::Win32::{
        Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute},
        UI::WindowsAndMessaging::IsIconic,
    };

    if hwnd.0.is_null() {
        return false;
    }
    // SAFETY: `hwnd` is a non-null window handle; `IsIconic` inspects state without retaining it.
    if unsafe { IsIconic(hwnd) }.as_bool() {
        return true;
    }
    let mut cloaked: u32 = 0;
    // SAFETY: `cloaked` is a valid mutable `u32` whose byte size is passed explicitly.
    if unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&raw mut cloaked).cast(),
            size_of::<u32>() as u32,
        )
    }
    .is_ok()
    {
        return cloaked != 0;
    }
    false
}

#[cfg(windows)]
fn is_hwnd_effectively_visible(hwnd: windows::Win32::Foundation::HWND) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::IsWindowVisible;

    if hwnd.0.is_null() {
        return false;
    }
    // SAFETY: `hwnd` is non-null; `IsWindowVisible` is a read-only Win32 window state query.
    if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
        return false;
    }
    !is_hwnd_cloaked_or_iconic(hwnd)
}

#[cfg(windows)]
fn real_hwnd<R: Runtime>(window: &tauri::Window<R>) -> Option<windows::Win32::Foundation::HWND> {
    use windows::Win32::{Foundation::HWND, UI::WindowsAndMessaging::IsWindow};

    let raw = window.hwnd().ok()?;
    if raw.0.is_null() || (raw.0 as isize) == isize::MIN {
        return None;
    }
    let hwnd = HWND(raw.0);
    // SAFETY: `IsWindow` safely validates whether `hwnd` refers to a live Win32 window.
    unsafe { IsWindow(Some(hwnd)) }.as_bool().then_some(hwnd)
}

pub(crate) fn is_window_effectively_visible<R: Runtime>(window: &tauri::Window<R>) -> bool {
    #[cfg(not(windows))]
    {
        matches!(window.is_visible(), Ok(true))
    }
    #[cfg(windows)]
    {
        matches!(window.is_visible(), Ok(true))
            && real_hwnd(window).is_none_or(|hwnd| !is_hwnd_cloaked_or_iconic(hwnd))
    }
}

#[cfg(windows)]
fn sync_windows_visibility<R: Runtime>(
    window: &tauri::WebviewWindow<R>,
    metrics: Option<&Metrics>,
    visibility: Option<&NiriVisibility>,
) {
    // Skip `MockRuntime` test windows that have no live Win32 HWND.
    let Some(hwnd) = real_hwnd(&window.as_ref().window()) else {
        return;
    };
    let visible = is_hwnd_effectively_visible(hwnd);
    if let Some(metrics) = metrics {
        if visible {
            metrics.mark_mapped();
        } else {
            metrics.mark_unmapped();
        }
    }
    if let Some(visibility) = visibility {
        visibility.publish(!visible);
    }
}

fn stop_system_monitor<R: Runtime>(manager: &impl Manager<R>) {
    if let (Some(session), Some(metrics)) = (
        manager.try_state::<Arc<SystemMonitorSession>>(),
        manager.try_state::<Metrics>(),
    ) {
        metrics.select_gpu(false);
        metrics.select_processes(false);
        session.stop(&metrics);
    }
}

#[derive(Default)]
pub(crate) struct ProjectDialogs(
    pub(crate) Arc<async_runtime::Mutex<()>>,
    async_runtime::Mutex<()>,
);

impl ProjectDialogs {
    pub(crate) fn try_lock_modal(
        &self,
    ) -> Result<tokio::sync::MutexGuard<'_, ()>, tokio::sync::TryLockError> {
        self.0.try_lock()
    }

    pub(crate) fn try_lock_modal_owned(
        &self,
    ) -> Result<tokio::sync::OwnedMutexGuard<()>, tokio::sync::TryLockError> {
        Arc::clone(&self.0).try_lock_owned()
    }

    pub(crate) fn try_lock_git_status(
        &self,
    ) -> Result<tokio::sync::MutexGuard<'_, ()>, tokio::sync::TryLockError> {
        self.1.try_lock()
    }
}

#[derive(Debug)]
enum CloseGate {
    AllowClose,
    PreventClose,
    RunFlow(Option<tokio::sync::OwnedMutexGuard<()>>),
}

fn acquire_close_gate(
    allow_close: &AtomicBool,
    closing_prompt_open: &AtomicBool,
    dialogs: Option<&ProjectDialogs>,
    has_supervisor: bool,
) -> CloseGate {
    if allow_close.load(Ordering::SeqCst) {
        return CloseGate::AllowClose;
    }
    let modal_guard = match dialogs {
        Some(dialogs) => match dialogs.try_lock_modal_owned() {
            Ok(guard) => Some(guard),
            Err(_) => return CloseGate::PreventClose,
        },
        None => None,
    };
    if !has_supervisor {
        return CloseGate::AllowClose;
    }
    if closing_prompt_open.swap(true, Ordering::SeqCst) {
        return CloseGate::PreventClose;
    }
    CloseGate::RunFlow(modal_guard)
}

pub fn build_main_window<R: Runtime>(app: &App<R>, storage_ready: bool) -> tauri::Result<()> {
    let config = app
        .config()
        .app
        .windows
        .iter()
        .find(|window| window.label == MAIN_WEBVIEW)
        .ok_or(tauri::Error::WindowNotFound)?;

    let (loaded, mut page_load) = async_runtime::channel(1);
    let mut builder = WebviewWindowBuilder::from_config(app, config)?;
    if !storage_ready {
        // Tauri requires a writable data directory even for an incognito WebView.
        let scratch = tempfile::Builder::new()
            .prefix("devos-webview-")
            .tempdir()?;
        builder = builder
            .incognito(true)
            .data_directory(scratch.path().to_path_buf());
        app.manage(scratch);
    }
    let window = builder
        .on_navigation(|url| allows_navigation(url, cfg!(dev)))
        .on_new_window(|_, _| NewWindowResponse::Deny)
        .on_page_load(move |window, page| {
            if page.event() == PageLoadEvent::Started {
                stop_system_monitor(&window);
            }
            if page.event() == PageLoadEvent::Finished && allows_navigation(page.url(), cfg!(dev)) {
                let _ = loaded.try_send(());
            }
        })
        .build()?;

    #[cfg(windows)]
    let windows_visibility = app
        .try_state::<Arc<NiriVisibility>>()
        .map(|state| state.inner().clone());
    #[cfg(windows)]
    let windows_metrics = app
        .try_state::<Metrics>()
        .map(|state| state.inner().clone());
    #[cfg(windows)]
    let window_destroyed = Arc::new(AtomicBool::new(false));

    if let Some(metrics) = app.try_state::<Metrics>() {
        let metrics = metrics.inner().clone();
        if let Some(session) = app.try_state::<Arc<SystemMonitorSession>>() {
            let session = session.inner().clone();
            let sampling_metrics = metrics.clone();
            async_runtime::spawn(async move { session.run(sampling_metrics).await });
        }
        #[cfg(target_os = "linux")]
        {
            let handle = app.handle().clone();
            window.with_webview(move |platform| {
                let widget = platform.inner();
                widget.connect_local("web-process-terminated", false, move |_| {
                    stop_system_monitor(&handle);
                    None
                });
                if !widget.is_mapped() {
                    metrics.mark_unmapped();
                }
                let on_map = metrics.clone();
                widget.connect_map(move |_| on_map.mark_mapped());
                widget.connect_unmap(move |_| metrics.mark_unmapped());
            })?;
        }
        #[cfg(windows)]
        {
            sync_windows_visibility(&window, Some(&metrics), windows_visibility.as_deref());
            if let Some(hwnd) = real_hwnd(&window.as_ref().window()) {
                let raw_hwnd = hwnd.0 as usize;
                let poll_metrics = metrics.clone();
                let poll_visibility = windows_visibility.clone();
                let poll_destroyed = Arc::clone(&window_destroyed);
                async_runtime::spawn(async move {
                    use windows::Win32::{Foundation::HWND, UI::WindowsAndMessaging::IsWindow};
                    let mut interval = tokio::time::interval(WINDOWS_VISIBILITY_POLL_INTERVAL);
                    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                    loop {
                        interval.tick().await;
                        if poll_destroyed.load(Ordering::SeqCst) {
                            break;
                        }
                        let hwnd = HWND(raw_hwnd as *mut core::ffi::c_void);
                        // SAFETY: `IsWindow` safely validates whether `hwnd` still refers to a live window.
                        if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
                            poll_metrics.mark_unmapped();
                            if let Some(vis) = &poll_visibility {
                                vis.publish(true);
                            }
                            break;
                        }
                        let visible = is_hwnd_effectively_visible(hwnd);
                        if visible {
                            poll_metrics.mark_mapped();
                        } else {
                            poll_metrics.mark_unmapped();
                        }
                        if let Some(vis) = &poll_visibility {
                            vis.publish(!visible);
                        }
                    }
                });
            }
        }
    }
    let listeners = app
        .try_state::<Listeners>()
        .map(|state| state.inner().clone());
    let allow_close = Arc::new(AtomicBool::new(false));
    let closing_prompt_open = Arc::new(AtomicBool::new(false));
    let close_window = window.clone();
    #[cfg(windows)]
    let event_metrics = windows_metrics.clone();
    #[cfg(windows)]
    let event_visibility = windows_visibility.clone();
    #[cfg(windows)]
    let event_destroyed = Arc::clone(&window_destroyed);
    window.on_window_event(move |event| match event {
        WindowEvent::Destroyed => {
            #[cfg(windows)]
            {
                event_destroyed.store(true, Ordering::SeqCst);
                if let Some(metrics) = &event_metrics {
                    metrics.mark_unmapped();
                }
                if let Some(vis) = &event_visibility {
                    vis.publish(true);
                }
            }
            stop_system_monitor(&close_window);
        }
        WindowEvent::Focused(focused) => {
            if !focused && let Some(listeners) = &listeners {
                listeners.mark_inactive();
            }
            #[cfg(windows)]
            sync_windows_visibility(
                &close_window,
                event_metrics.as_ref(),
                event_visibility.as_deref(),
            );
        }
        #[cfg(windows)]
        WindowEvent::Resized(_) | WindowEvent::Moved(_) => {
            sync_windows_visibility(
                &close_window,
                event_metrics.as_ref(),
                event_visibility.as_deref(),
            );
        }
        WindowEvent::CloseRequested { api, .. } => {
            let app_handle = close_window.app_handle();
            let dialogs = app_handle.try_state::<ProjectDialogs>();
            let supervisor = app_handle.try_state::<ServiceSupervisor>();
            let modal_guard = match acquire_close_gate(
                &allow_close,
                &closing_prompt_open,
                dialogs.as_deref(),
                supervisor.is_some(),
            ) {
                CloseGate::AllowClose => return,
                CloseGate::PreventClose => {
                    api.prevent_close();
                    return;
                }
                CloseGate::RunFlow(guard) => guard,
            };
            let Some(supervisor) = supervisor else {
                return;
            };
            api.prevent_close();
            let supervisor = supervisor.inner().clone();
            let window_for_prompt = close_window.clone();
            let allow_close = Arc::clone(&allow_close);
            let closing_prompt_open = Arc::clone(&closing_prompt_open);
            #[cfg(target_os = "linux")]
            let dotfile_writes = app_handle
                .try_state::<Arc<DotfileWriteGate>>()
                .map(|state| state.inner().clone());
            let profiles = app_handle
                .try_state::<Arc<ProfileRunner>>()
                .map(|state| state.inner().clone());
            async_runtime::spawn(async move {
                let win_profile_prompt = window_for_prompt.clone();
                let win_profile_stalled = window_for_prompt.clone();
                let win_close = window_for_prompt.clone();
                let win_prompt = window_for_prompt.clone();
                let win_stop_err = window_for_prompt.clone();
                let win_leave_err = window_for_prompt.clone();
                run_window_close_flow(
                    profiles.as_deref(),
                    Duration::from_secs(15),
                    &supervisor,
                    &allow_close,
                    &closing_prompt_open,
                    modal_guard,
                    #[cfg(target_os = "linux")]
                    dotfile_writes.as_deref(),
                    async move || profile_close_dialog(&win_profile_prompt, false).await,
                    async move || {
                        profile_close_dialog(&win_profile_stalled, true).await;
                    },
                    move || win_close.close().is_ok(),
                    async move |active_count| {
                        prompt_close_with_running_services(&win_prompt, active_count).await
                    },
                    async move || {
                        show_stop_all_failed_dialog(&win_stop_err).await;
                    },
                    async move |detail| {
                        show_leave_running_failed_dialog(&win_leave_err, &detail).await;
                    },
                )
                .await;
            });
        }
        _ => {}
    });

    async_runtime::spawn(async move {
        let _ = tokio::time::timeout(MAIN_WINDOW_LOAD_TIMEOUT, page_load.recv()).await;
        if window.show().is_err() {
            eprintln!("DevOS could not show its main window.");
        }
        #[cfg(windows)]
        sync_windows_visibility(
            &window,
            windows_metrics.as_ref(),
            windows_visibility.as_deref(),
        );
    });

    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ShutdownChoice {
    StopAndQuit,
    LeaveRunningAndQuit,
    Cancel,
}

#[allow(clippy::too_many_arguments)]
async fn run_window_close_flow(
    profiles: Option<&ProfileRunner>,
    profile_settle_timeout: Duration,
    supervisor: &ServiceSupervisor,
    allow_close: &AtomicBool,
    closing_prompt_open: &AtomicBool,
    modal_guard: Option<tokio::sync::OwnedMutexGuard<()>>,
    #[cfg(target_os = "linux")] dotfile_writes: Option<&DotfileWriteGate>,
    prompt_profile_close: impl AsyncFnOnce() -> bool,
    on_profile_stalled: impl AsyncFnOnce(),
    close_window: impl FnOnce() -> bool,
    prompt_choice: impl AsyncFnOnce(usize) -> ShutdownChoice,
    on_stop_failed: impl AsyncFnOnce(),
    on_leave_failed: impl AsyncFnOnce(String),
) {
    if let Some(profiles) = profiles
        && let Some(run_id) = profiles.pause_for_close()
    {
        if !prompt_profile_close().await {
            profiles.reopen();
            closing_prompt_open.store(false, Ordering::SeqCst);
            return;
        }
        profiles.cancel_for_close(run_id);
        if tokio::time::timeout(profile_settle_timeout, profiles.wait_idle())
            .await
            .is_err()
        {
            on_profile_stalled().await;
            profiles.reopen();
            closing_prompt_open.store(false, Ordering::SeqCst);
            return;
        }
    }
    run_close_request_flow(
        supervisor,
        allow_close,
        closing_prompt_open,
        modal_guard,
        #[cfg(target_os = "linux")]
        dotfile_writes,
        close_window,
        prompt_choice,
        on_stop_failed,
        on_leave_failed,
    )
    .await;
    if !allow_close.load(Ordering::SeqCst)
        && let Some(profiles) = profiles
    {
        profiles.reopen();
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_close_request_flow(
    supervisor: &ServiceSupervisor,
    allow_close: &AtomicBool,
    closing_prompt_open: &AtomicBool,
    modal_guard: Option<tokio::sync::OwnedMutexGuard<()>>,
    #[cfg(target_os = "linux")] dotfile_writes: Option<&DotfileWriteGate>,
    close_window: impl FnOnce() -> bool,
    prompt_choice: impl AsyncFnOnce(usize) -> ShutdownChoice,
    on_stop_failed: impl AsyncFnOnce(),
    on_leave_failed: impl AsyncFnOnce(String),
) {
    let _modal_guard = modal_guard;
    let active_count = supervisor.begin_close_check().await;
    let should_close = if active_count == 0 {
        true
    } else {
        match prompt_choice(active_count).await {
            ShutdownChoice::StopAndQuit => {
                if supervisor.stop_all_on_shutdown().await {
                    true
                } else {
                    supervisor.reopen_start_admission();
                    on_stop_failed().await;
                    false
                }
            }
            ShutdownChoice::LeaveRunningAndQuit => match supervisor.leave_running_on_exit().await {
                Ok(()) => true,
                Err(err) => {
                    supervisor.reopen_start_admission();
                    on_leave_failed(err.to_string()).await;
                    false
                }
            },
            ShutdownChoice::Cancel => {
                supervisor.reopen_start_admission();
                false
            }
        }
    };
    if should_close {
        #[cfg(target_os = "linux")]
        if let Some(writes) = dotfile_writes {
            writes.prepare_to_close().await;
        }
        allow_close.store(true, Ordering::SeqCst);
        if close_window() {
            return;
        }
        allow_close.store(false, Ordering::SeqCst);
        #[cfg(target_os = "linux")]
        if let Some(writes) = dotfile_writes {
            writes.reopen();
        }
        supervisor.reopen_start_admission();
    }
    closing_prompt_open.store(false, Ordering::SeqCst);
}

#[cfg(target_os = "linux")]
async fn profile_close_dialog<R: Runtime>(window: &tauri::WebviewWindow<R>, stalled: bool) -> bool {
    let (sender, mut receiver) = async_runtime::channel(1);
    let target = window.clone();
    if window.run_on_main_thread(move || {
        let Ok(parent) = target.gtk_window() else {
            let _ = sender.try_send(false);
            return;
        };
        let (title, primary, detail) = if stalled {
            ("Profile still settling", "The current profile step is still settling.",
             "DevOS will stay open. Remaining steps are cancelled. Try closing again after the current step has settled.")
        } else {
            ("Profile running", "Cancel this profile before quitting?",
             "The current step may finish and earlier changes will stay applied. DevOS will skip remaining steps.")
        };
        let dialog = MessageDialog::builder()
            .transient_for(&parent).modal(true).title(title)
            .message_type(MessageType::Warning).buttons(ButtonsType::None)
            .use_markup(false)
            .text(primary).secondary_text(detail).build();
        dialog.set_secondary_use_markup(false);
        dialog.add_button(if stalled { "OK" } else { "Keep app open" }, ResponseType::Cancel);
        if !stalled {
            dialog.add_button("Cancel profile and continue quitting", ResponseType::Accept);
        }
        dialog.set_default_response(ResponseType::Cancel);
        let accepted = dialog.run() == ResponseType::Accept;
        dialog.close();
        let _ = sender.try_send(accepted);
    }).is_err() { return false; }
    receiver.recv().await.unwrap_or(false)
}

#[cfg(windows)]
async fn profile_close_dialog<R: Runtime>(window: &tauri::WebviewWindow<R>, stalled: bool) -> bool {
    let (sender, mut receiver) = async_runtime::channel(1);
    let win = window.clone();
    if window
        .run_on_main_thread(move || {
            let Some(owner) = real_hwnd(&win.as_ref().window()) else {
                let _ = sender.try_send(false);
                return;
            };
            let accepted = if stalled {
                let _ = crate::windows_dialogs::show_warning_alert(
                    owner,
                    "Profile still settling",
                    "The current profile step is still settling.",
                    "DevOS will stay open. Remaining steps are cancelled. Try closing again after the current step has settled.",
                );
                false
            } else {
                crate::windows_dialogs::prompt_close_running_profile(owner).unwrap_or(false)
            };
            let _ = sender.try_send(accepted);
        })
        .is_err()
    {
        return false;
    }
    receiver.recv().await.unwrap_or(false)
}

fn format_close_prompt_description(active_count: usize) -> String {
    let count = active_count.max(1);
    let plural = if count == 1 {
        "1 owned service is still active."
    } else {
        "Owned services are still active."
    };
    #[cfg(target_os = "linux")]
    {
        format!(
            "{plural} Active runs: {count}.\n\nStopping services sends SIGTERM to each service process group (5-second timeout). Leaving them running marks their DevOS state unknown while keeping them alive outside DevOS."
        )
    }
    #[cfg(windows)]
    {
        format!(
            "{plural} Active runs: {count}.\n\nStopping services sends a graceful stop signal (WM_CLOSE / CTRL_C, 5-second timeout) to each service. Leaving them running detaches their Job Objects and marks their DevOS state unknown while keeping them alive outside DevOS."
        )
    }
}

#[cfg(windows)]
async fn prompt_close_with_running_services<R: Runtime>(
    window: &tauri::WebviewWindow<R>,
    active_count: usize,
) -> ShutdownChoice {
    let (sender, mut receiver) = async_runtime::channel(1);
    let win = window.clone();
    if window
        .run_on_main_thread(move || {
            let Some(owner) = real_hwnd(&win.as_ref().window()) else {
                let _ = sender.try_send(ShutdownChoice::Cancel);
                return;
            };
            let description = format_close_prompt_description(active_count);
            let choice =
                match crate::windows_dialogs::prompt_close_running_services(owner, &description) {
                    Ok(crate::windows_dialogs::ClosePromptChoice::StopAndQuit) => {
                        ShutdownChoice::StopAndQuit
                    }
                    Ok(crate::windows_dialogs::ClosePromptChoice::LeaveRunningAndQuit) => {
                        ShutdownChoice::LeaveRunningAndQuit
                    }
                    _ => ShutdownChoice::Cancel,
                };
            let _ = sender.try_send(choice);
        })
        .is_err()
    {
        return ShutdownChoice::Cancel;
    }
    receiver.recv().await.unwrap_or(ShutdownChoice::Cancel)
}

#[cfg(windows)]
async fn show_stop_all_failed_dialog<R: Runtime>(window: &tauri::WebviewWindow<R>) {
    let (sender, mut receiver) = async_runtime::channel(1);
    let win = window.clone();
    if window
        .run_on_main_thread(move || {
            if let Some(owner) = real_hwnd(&win.as_ref().window()) {
                let _ = crate::windows_dialogs::show_warning_alert(
                    owner,
                    "Services still running",
                    "DevOS stayed open because services did not stop in time",
                    "One or more owned services did not exit within the 5-second graceful stop timeout or could not be signaled. Open Services to Force stop stubborn runs, or close again and choose Leave running & quit.",
                );
            }
            let _ = sender.try_send(());
        })
        .is_ok()
    {
        let _ = receiver.recv().await;
    }
}

#[cfg(windows)]
async fn show_leave_running_failed_dialog<R: Runtime>(
    window: &tauri::WebviewWindow<R>,
    detail: &str,
) {
    let (sender, mut receiver) = async_runtime::channel(1);
    let win = window.clone();
    let detail = detail.to_owned();
    if window
        .run_on_main_thread(move || {
            if let Some(owner) = real_hwnd(&win.as_ref().window()) {
                let content = format!(
                    "DevOS could not record running services as unknown in local storage ({detail}). Ownership was retained and the window remains open."
                );
                let _ = crate::windows_dialogs::show_warning_alert(
                    owner,
                    "Could not release running services",
                    "DevOS stayed open to keep supervision",
                    &content,
                );
            }
            let _ = sender.try_send(());
        })
        .is_ok()
    {
        let _ = receiver.recv().await;
    }
}

#[cfg(target_os = "linux")]
async fn prompt_close_with_running_services<R: Runtime>(
    window: &tauri::WebviewWindow<R>,
    active_count: usize,
) -> ShutdownChoice {
    const LEAVE_RUNNING_ID: u16 = 1;
    const STOP_AND_QUIT_ID: u16 = 2;

    let (sender, mut receiver) = async_runtime::channel(1);
    let win = window.clone();
    if window
        .run_on_main_thread(move || {
            let Ok(parent) = win.gtk_window() else {
                let _ = sender.try_send(ShutdownChoice::Cancel);
                return;
            };
            let description = format_close_prompt_description(active_count);
            let dialog = MessageDialog::builder()
                .transient_for(&parent)
                .modal(true)
                .message_type(MessageType::Warning)
                .buttons(ButtonsType::None)
                .use_markup(false)
                .title("Running services")
                .text("Stop running services before quitting?")
                .secondary_text(description)
                .build();
            dialog.set_secondary_use_markup(false);
            dialog.add_button("Cancel", ResponseType::Cancel);
            dialog.add_button(
                "Leave running & quit",
                ResponseType::Other(LEAVE_RUNNING_ID),
            );
            dialog.add_button(
                "Stop services & quit",
                ResponseType::Other(STOP_AND_QUIT_ID),
            );
            dialog.set_default_response(ResponseType::Cancel);
            let response = dialog.run();
            dialog.close();
            let choice = match response {
                ResponseType::Other(STOP_AND_QUIT_ID) => ShutdownChoice::StopAndQuit,
                ResponseType::Other(LEAVE_RUNNING_ID) => ShutdownChoice::LeaveRunningAndQuit,
                _ => ShutdownChoice::Cancel,
            };
            let _ = sender.try_send(choice);
        })
        .is_err()
    {
        return ShutdownChoice::Cancel;
    }

    receiver.recv().await.unwrap_or(ShutdownChoice::Cancel)
}

#[cfg(target_os = "linux")]
async fn show_stop_all_failed_dialog<R: Runtime>(window: &tauri::WebviewWindow<R>) {
    let (sender, mut receiver) = async_runtime::channel(1);
    let win = window.clone();
    if window
        .run_on_main_thread(move || {
            if let Ok(parent) = win.gtk_window() {
                let dialog = MessageDialog::builder()
                    .transient_for(&parent)
                    .modal(true)
                    .message_type(MessageType::Warning)
                    .buttons(ButtonsType::Close)
                    .use_markup(false)
                    .title("Services still running")
                    .text("DevOS stayed open because services did not stop in time")
                    .secondary_text(
                        "One or more owned services did not exit within the 5-second SIGTERM timeout or could not be signaled. Open Services to Force stop stubborn runs, or close again and choose Leave running & quit.",
                    )
                    .build();
                dialog.set_secondary_use_markup(false);
                dialog.run();
                dialog.close();
            }
            let _ = sender.try_send(());
        })
        .is_ok()
    {
        let _ = receiver.recv().await;
    }
}

#[cfg(target_os = "linux")]
async fn show_leave_running_failed_dialog<R: Runtime>(
    window: &tauri::WebviewWindow<R>,
    detail: &str,
) {
    let (sender, mut receiver) = async_runtime::channel(1);
    let win = window.clone();
    let detail = detail.to_owned();
    if window
        .run_on_main_thread(move || {
            if let Ok(parent) = win.gtk_window() {
                let dialog = MessageDialog::builder()
                    .transient_for(&parent)
                    .modal(true)
                    .message_type(MessageType::Error)
                    .buttons(ButtonsType::Close)
                    .use_markup(false)
                    .title("Could not release running services")
                    .text("DevOS stayed open to keep supervision")
                    .secondary_text(format!(
                        "DevOS could not record running services as unknown in local storage ({detail}). Ownership was retained and the window remains open."
                    ))
                    .build();
                dialog.set_secondary_use_markup(false);
                dialog.run();
                dialog.close();
            }
            let _ = sender.try_send(());
        })
        .is_ok()
    {
        let _ = receiver.recv().await;
    }
}

fn allows_navigation(url: &Url, development: bool) -> bool {
    allows_navigation_for_platform(url, development, cfg!(windows))
}

fn allows_navigation_for_platform(url: &Url, development: bool, windows: bool) -> bool {
    let expected = if development {
        ("http", Some("127.0.0.1"), Some(1420))
    } else if windows {
        ("http", Some("tauri.localhost"), None)
    } else {
        ("tauri", Some("localhost"), None)
    };

    (url.scheme(), url.host_str(), url.port()) == expected
        && url.username().is_empty()
        && url.password().is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn navigation_allows_only_the_origin_for_the_build_mode() {
        let linux_pairs = [
            ("tauri://localhost/settings#appearance", false, true),
            ("http://tauri.localhost/settings", false, false),
            ("http://127.0.0.1:1420/settings", true, true),
            ("tauri://localhost/", true, false),
            ("http://127.0.0.1:1420/", false, false),
            ("http://127.0.0.1:1421/", true, false),
            ("http://localhost:1420/", true, false),
            ("http://someone@127.0.0.1:1420/", true, false),
            ("https://example.invalid/", true, false),
            ("https://example.invalid/", false, false),
            ("tauri://localhost.example.invalid/", false, false),
            ("file:///tmp/devos.html", false, false),
        ];
        for (url, dev, allowed) in linux_pairs {
            assert_eq!(
                allows_navigation_for_platform(&Url::parse(url).unwrap(), dev, false),
                allowed,
                "linux {url} (dev={dev})"
            );
        }

        let windows_pairs = [
            ("http://tauri.localhost/settings#appearance", false, true),
            ("http://tauri.localhost:8080/", false, false),
            ("https://tauri.localhost/", false, false),
            ("tauri://localhost/", false, false),
            ("http://someone@tauri.localhost/", false, false),
            ("http://127.0.0.1:1420/settings", true, true),
            ("http://tauri.localhost/", true, false),
            ("http://127.0.0.1:1420/", false, false),
            ("https://example.invalid/", false, false),
            ("file:///C:/devos.html", false, false),
        ];
        for (url, dev, allowed) in windows_pairs {
            assert_eq!(
                allows_navigation_for_platform(&Url::parse(url).unwrap(), dev, true),
                allowed,
                "windows {url} (dev={dev})"
            );
        }
    }

    #[test]
    fn close_gate_blocks_window_close_while_modal_dialog_is_open() {
        let allow_close = AtomicBool::new(false);
        let closing_prompt_open = AtomicBool::new(false);
        let dialogs = ProjectDialogs::default();
        let modal = dialogs.try_lock_modal().unwrap();
        assert!(matches!(
            acquire_close_gate(&allow_close, &closing_prompt_open, Some(&dialogs), true),
            CloseGate::PreventClose
        ));
        drop(modal);
        assert!(matches!(
            acquire_close_gate(&allow_close, &closing_prompt_open, Some(&dialogs), true),
            CloseGate::RunFlow(Some(_))
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn stalled_dotfile_write_allows_close_after_bounded_wait() {
        use crate::repositories::{projects::Probe, settings::SettingsRepository};

        tauri::async_runtime::block_on(async {
            let data = tempfile::tempdir().unwrap();
            let app_data = data.path().join("app-data");
            let store = SettingsRepository::open(&app_data).await.unwrap();
            let supervisor = ServiceSupervisor::open_for_test(
                &app_data,
                store.pool().clone(),
                Duration::from_millis(150),
                Probe::Linux,
            )
            .await;
            let allow_close = AtomicBool::new(false);
            let closing_prompt_open = AtomicBool::new(false);
            let dialogs = ProjectDialogs::default();
            let writes = DotfileWriteGate::default();
            // This permit represents a worker still blocked in filesystem I/O.
            let stalled = writes.try_admit().unwrap();
            let CloseGate::RunFlow(guard) =
                acquire_close_gate(&allow_close, &closing_prompt_open, Some(&dialogs), true)
            else {
                panic!("closing must be admitted while a dotfile write is in progress");
            };

            tokio::time::timeout(
                Duration::from_secs(4),
                run_close_request_flow(
                    &supervisor,
                    &allow_close,
                    &closing_prompt_open,
                    guard,
                    Some(&writes),
                    || true,
                    async |_| panic!("unexpected prompt on zero active runs"),
                    async || panic!("unexpected stop failed dialog"),
                    async |_| panic!("unexpected leave failed dialog"),
                ),
            )
            .await
            .expect("closing must have a deadline");
            assert!(allow_close.load(Ordering::SeqCst));
            drop(stalled);
            assert!(writes.try_admit().is_none());
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn close_flow_reports_stop_timeout_reopens_admission_and_avoids_zero_count_prompts() {
        use std::{
            ffi::OsString, fs, os::unix::fs::PermissionsExt, sync::atomic::AtomicUsize,
            time::Instant,
        };
        use tempfile::tempdir;
        use uuid::Uuid;

        use crate::repositories::{
            projects::Probe,
            services::{ServiceDefinitionInput, ServiceMutationResult, env::ExecutionEnv},
            settings::SettingsRepository,
        };

        assert!(
            format_close_prompt_description(1)
                .starts_with("1 owned service is still active. Active runs: 1.")
        );
        assert!(
            format_close_prompt_description(2)
                .starts_with("Owned services are still active. Active runs: 2.")
        );
        assert!(!format_close_prompt_description(0).contains("Active runs: 0."));

        async_runtime::block_on(async {
            let fixture = tempdir().unwrap();
            let app_data = fixture.path().join("app-data");
            let project_dir = fixture.path().join("proj");
            let bin_dir = fixture.path().join("bin");
            fs::create_dir(&project_dir).unwrap();
            fs::create_dir(&bin_dir).unwrap();

            let pid_file = fixture.path().join("stubborn.pid");
            let stubborn_src = fixture.path().join("stubborn.rs");
            let stubborn_bin = bin_dir.join("stubborn");
            fs::write(
                &stubborn_src,
                r#"
                unsafe extern "C" { fn signal(sig: i32, handler: usize) -> usize; }
                fn main() {
                    unsafe { signal(15, 1); }
                    let args: Vec<String> = std::env::args().collect();
                    std::fs::write(&args[1], std::process::id().to_string()).unwrap();
                    std::thread::sleep(std::time::Duration::from_secs(30));
                }
                "#,
            )
            .unwrap();
            let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
            assert!(
                std::process::Command::new(rustc)
                    .arg(&stubborn_src)
                    .arg("-o")
                    .arg(&stubborn_bin)
                    .status()
                    .unwrap()
                    .success()
            );
            fs::set_permissions(&stubborn_bin, fs::Permissions::from_mode(0o755)).unwrap();

            let clean_bin = bin_dir.join("clean.sh");
            fs::write(&clean_bin, "#!/bin/sh\nPATH=/usr/bin:/bin exec sleep 5\n").unwrap();
            fs::set_permissions(&clean_bin, fs::Permissions::from_mode(0o755)).unwrap();

            let store = SettingsRepository::open(&app_data).await.unwrap();
            let (_, proj) = store.projects().register(project_dir).await.unwrap();
            let project_id: Uuid =
                serde_json::from_value(serde_json::to_value(proj).unwrap()["id"].clone()).unwrap();

            let exec_env = ExecutionEnv {
                path_os: Some(bin_dir.as_os_str().to_owned()),
                vars: vec![
                    (OsString::from("PATH"), bin_dir.as_os_str().to_owned()),
                    (OsString::from("HOME"), OsString::from("/tmp")),
                ],
            };

            let ServiceMutationResult::Saved {
                definition: stubborn_def,
                ..
            } = store
                .services()
                .create_with_env_and_approval(
                    ServiceDefinitionInput {
                        project_id,
                        name: "Stubborn".into(),
                        executable: stubborn_bin.to_str().unwrap().to_owned(),
                        args: vec![pid_file.to_str().unwrap().to_owned()],
                        relative_cwd: String::new(),
                        health_url: None,
                        manifest_source: None,
                        manifest_script_name: None,
                        converted_from_script: None,
                    },
                    exec_env.clone(),
                    async |_| Ok(true),
                )
                .await
                .unwrap()
            else {
                panic!("expected saved stubborn service");
            };
            let stubborn_id = Uuid::parse_str(&stubborn_def.id).unwrap();

            let ServiceMutationResult::Saved {
                definition: clean_def,
                ..
            } = store
                .services()
                .create_with_env_and_approval(
                    ServiceDefinitionInput {
                        project_id,
                        name: "Clean".into(),
                        executable: clean_bin.to_str().unwrap().to_owned(),
                        args: Vec::new(),
                        relative_cwd: String::new(),
                        health_url: None,
                        manifest_source: None,
                        manifest_script_name: None,
                        converted_from_script: None,
                    },
                    exec_env.clone(),
                    async |_| Ok(true),
                )
                .await
                .unwrap()
            else {
                panic!("expected saved clean service");
            };
            let clean_id = Uuid::parse_str(&clean_def.id).unwrap();

            let supervisor = ServiceSupervisor::open_for_test(
                &app_data,
                store.pool().clone(),
                Duration::from_millis(150),
                Probe::Linux,
            )
            .await;

            // 1a. Zero active runs when close_window() returns false resets flags and reopens start admission.
            let allow_close_fail = AtomicBool::new(false);
            let closing_fail = AtomicBool::new(true);
            run_close_request_flow(
                &supervisor,
                &allow_close_fail,
                &closing_fail,
                None,
                None,
                || false,
                async |_| panic!("unexpected prompt on zero active runs"),
                async || panic!("unexpected stop failed dialog"),
                async |_| panic!("unexpected leave failed dialog"),
            )
            .await;
            assert!(!allow_close_fail.load(Ordering::SeqCst));
            assert!(!closing_fail.load(Ordering::SeqCst));

            let probe_run = supervisor
                .start_service_with_env(clean_id, exec_env.clone())
                .await
                .expect("start admission must reopen when close_window() returns false on 0 runs");
            // 1b. StopAndQuit when close_window() returns false also reopens start admission.
            let allow_close_stop_fail = AtomicBool::new(false);
            let closing_stop_fail = AtomicBool::new(true);
            run_close_request_flow(
                &supervisor,
                &allow_close_stop_fail,
                &closing_stop_fail,
                None,
                None,
                || false,
                async |_| ShutdownChoice::StopAndQuit,
                async || panic!("unexpected stop failed dialog"),
                async |_| panic!("unexpected leave failed dialog"),
            )
            .await;
            assert!(!allow_close_stop_fail.load(Ordering::SeqCst));
            assert!(!closing_stop_fail.load(Ordering::SeqCst));
            let _ = probe_run;

            // 1c. LeaveRunningAndQuit when close_window() returns false also reopens start admission.
            let leave_fail_run = supervisor
                .start_service_with_env(clean_id, exec_env.clone())
                .await
                .expect(
                    "start admission must reopen when StopAndQuit close_window() returns false",
                );
            let leave_fail_pid_guard = leave_fail_run.run_id.clone();
            let allow_close_leave_fail = AtomicBool::new(false);
            let closing_leave_fail = AtomicBool::new(true);
            run_close_request_flow(
                &supervisor,
                &allow_close_leave_fail,
                &closing_leave_fail,
                None,
                None,
                || false,
                async |_| ShutdownChoice::LeaveRunningAndQuit,
                async || panic!("unexpected stop failed dialog"),
                async |_| panic!("unexpected leave failed dialog"),
            )
            .await;
            assert!(!allow_close_leave_fail.load(Ordering::SeqCst));
            assert!(!closing_leave_fail.load(Ordering::SeqCst));
            let _ = leave_fail_pid_guard;
            let post_leave_run = supervisor
                .start_service_with_env(clean_id, exec_env.clone())
                .await
                .expect("start admission must reopen when LeaveRunningAndQuit close_window() returns false");
            supervisor
                .stop_service(Uuid::parse_str(&post_leave_run.run_id).unwrap())
                .await
                .unwrap();

            // 1d. Zero active runs closes immediately without invoking prompt.
            let allow_close = AtomicBool::new(false);
            let closing_prompt_open = AtomicBool::new(true);
            let closed_calls = AtomicUsize::new(0);
            let prompt_calls = AtomicUsize::new(0);
            run_close_request_flow(
                &supervisor,
                &allow_close,
                &closing_prompt_open,
                None,
                None,
                || {
                    closed_calls.fetch_add(1, Ordering::SeqCst);
                    true
                },
                async |_| {
                    prompt_calls.fetch_add(1, Ordering::SeqCst);
                    ShutdownChoice::Cancel
                },
                async || panic!("unexpected stop failed dialog"),
                async |_| panic!("unexpected leave failed dialog"),
            )
            .await;
            assert!(allow_close.load(Ordering::SeqCst));
            assert_eq!(closed_calls.load(Ordering::SeqCst), 1);
            assert_eq!(prompt_calls.load(Ordering::SeqCst), 0);
            supervisor.reopen_start_admission();

            // 2. Stubborn run + StopAndQuit times out: shows stop-failed dialog, keeps window open,
            // resets closing_prompt_open AFTER dialog dismissal, and reopens start admission.
            let _stubborn_run = supervisor
                .start_service_with_env(stubborn_id, exec_env.clone())
                .await
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !pid_file.exists() && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let stubborn_pid: i32 = fs::read_to_string(&pid_file)
                .unwrap()
                .trim()
                .parse()
                .unwrap();

            let allow_close = AtomicBool::new(false);
            let closing_prompt_open = AtomicBool::new(true);
            let stop_failed_dialogs = AtomicUsize::new(0);
            let prompt_seen_count = AtomicUsize::new(0);
            let prompt_open_during_dialog = AtomicBool::new(false);
            run_close_request_flow(
                &supervisor,
                &allow_close,
                &closing_prompt_open,
                None,
                None,
                || {
                    panic!("window must not close when stop_all_on_shutdown returns false");
                },
                async |count| {
                    prompt_seen_count.store(count, Ordering::SeqCst);
                    ShutdownChoice::StopAndQuit
                },
                async || {
                    prompt_open_during_dialog
                        .store(closing_prompt_open.load(Ordering::SeqCst), Ordering::SeqCst);
                    stop_failed_dialogs.fetch_add(1, Ordering::SeqCst);
                },
                async |_| panic!("unexpected leave failed dialog"),
            )
            .await;

            assert_eq!(prompt_seen_count.load(Ordering::SeqCst), 1);
            assert_eq!(stop_failed_dialogs.load(Ordering::SeqCst), 1);
            assert!(prompt_open_during_dialog.load(Ordering::SeqCst));
            assert!(!allow_close.load(Ordering::SeqCst));
            assert!(!closing_prompt_open.load(Ordering::SeqCst));

            // Start admission was reopened, so starting Clean succeeds and StopAndQuit stops Clean once Stubborn is left/killed.
            let clean_run = supervisor
                .start_service_with_env(clean_id, exec_env)
                .await
                .unwrap();
            supervisor
                .stop_service(Uuid::parse_str(&clean_run.run_id).unwrap())
                .await
                .unwrap();

            // Clean up stubborn process group via LeaveRunningAndQuit + SIGKILL on its process group.
            let allow_close_leave = AtomicBool::new(false);
            let closing_leave = AtomicBool::new(true);
            let leave_closed = AtomicBool::new(false);
            run_close_request_flow(
                &supervisor,
                &allow_close_leave,
                &closing_leave,
                None,
                None,
                || {
                    leave_closed.store(true, Ordering::SeqCst);
                    true
                },
                async |_| ShutdownChoice::LeaveRunningAndQuit,
                async || panic!("unexpected stop failed dialog"),
                async |err| panic!("unexpected leave failed dialog: {err}"),
            )
            .await;
            assert!(allow_close_leave.load(Ordering::SeqCst));
            assert!(leave_closed.load(Ordering::SeqCst));
            // SAFETY: stubborn_pid created its own process group (`setpgid(0, 0)`) in the test shim.
            unsafe {
                let _ = libc::kill(-stubborn_pid, libc::SIGKILL);
            }
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn close_gate_coordinates_modal_lock_and_leave_running_failure_retains_supervision() {
        use std::{ffi::OsString, fs, os::unix::fs::PermissionsExt, sync::atomic::AtomicUsize};
        use tempfile::tempdir;
        use uuid::Uuid;

        use crate::repositories::{
            projects::Probe,
            services::{ServiceDefinitionInput, ServiceMutationResult, env::ExecutionEnv},
            settings::SettingsRepository,
        };

        let dialogs = ProjectDialogs::default();
        let allow_close = AtomicBool::new(false);
        let closing_prompt_open = AtomicBool::new(false);

        // 1. An active GTK modal blocks CloseRequested (with or without ServiceSupervisor)
        //    while leaving git_status lock completely unblocked.
        let held_modal = dialogs.try_lock_modal().unwrap();
        assert!(dialogs.try_lock_git_status().is_ok());
        assert!(matches!(
            acquire_close_gate(&allow_close, &closing_prompt_open, Some(&dialogs), true),
            CloseGate::PreventClose
        ));
        assert!(matches!(
            acquire_close_gate(&allow_close, &closing_prompt_open, Some(&dialogs), false),
            CloseGate::PreventClose
        ));
        assert!(!allow_close.load(Ordering::SeqCst));
        assert!(!closing_prompt_open.load(Ordering::SeqCst));
        drop(held_modal);

        // 2. While git_status is running, CloseRequested still acquires the modal lock cleanly.
        let git_guard = dialogs.try_lock_git_status().unwrap();
        let CloseGate::RunFlow(Some(close_modal_guard)) =
            acquire_close_gate(&allow_close, &closing_prompt_open, Some(&dialogs), true)
        else {
            panic!("expected RunFlow with modal guard while git_status runs");
        };
        assert!(closing_prompt_open.load(Ordering::SeqCst));
        assert!(dialogs.try_lock_modal().is_err());
        assert!(dialogs.0.try_lock().is_err());
        assert!(matches!(
            acquire_close_gate(&allow_close, &closing_prompt_open, Some(&dialogs), true),
            CloseGate::PreventClose
        ));
        // Re-entrant close after allow_close = true is permitted even before guard drops.
        allow_close.store(true, Ordering::SeqCst);
        assert!(matches!(
            acquire_close_gate(&allow_close, &closing_prompt_open, Some(&dialogs), true),
            CloseGate::AllowClose
        ));
        allow_close.store(false, Ordering::SeqCst);
        closing_prompt_open.store(false, Ordering::SeqCst);
        drop(close_modal_guard);
        drop(git_guard);
        assert!(dialogs.try_lock_modal().is_ok());

        // 3. LeaveRunningAndQuit database failure invokes on_leave_failed while holding modal lock,
        //    retains supervision, reopens admission, and releases modal lock once dismissed.
        async_runtime::block_on(async {
            let fixture = tempdir().unwrap();
            let app_data = fixture.path().join("app-data");
            let project_dir = fixture.path().join("proj");
            let bin_dir = fixture.path().join("bin");
            fs::create_dir(&project_dir).unwrap();
            fs::create_dir(&bin_dir).unwrap();

            let sleep_bin = bin_dir.join("hold.sh");
            fs::write(&sleep_bin, "#!/bin/sh\nPATH=/usr/bin:/bin exec sleep 30\n").unwrap();
            fs::set_permissions(&sleep_bin, fs::Permissions::from_mode(0o755)).unwrap();

            let store = SettingsRepository::open(&app_data).await.unwrap();
            let (_, proj) = store.projects().register(project_dir).await.unwrap();
            let project_id: Uuid =
                serde_json::from_value(serde_json::to_value(proj).unwrap()["id"].clone()).unwrap();

            let exec_env = ExecutionEnv {
                path_os: Some(bin_dir.as_os_str().to_owned()),
                vars: vec![
                    (OsString::from("PATH"), bin_dir.as_os_str().to_owned()),
                    (OsString::from("HOME"), OsString::from("/tmp")),
                ],
            };

            let ServiceMutationResult::Saved { definition, .. } = store
                .services()
                .create_with_env_and_approval(
                    ServiceDefinitionInput {
                        project_id,
                        name: "Hold".into(),
                        executable: sleep_bin.to_str().unwrap().to_owned(),
                        args: Vec::new(),
                        relative_cwd: String::new(),
                        health_url: None,
                        manifest_source: None,
                        manifest_script_name: None,
                        converted_from_script: None,
                    },
                    exec_env.clone(),
                    async |_| Ok(true),
                )
                .await
                .unwrap()
            else {
                panic!("expected saved service");
            };
            let service_id = Uuid::parse_str(&definition.id).unwrap();

            let supervisor = ServiceSupervisor::open_for_test(
                &app_data,
                store.pool().clone(),
                Duration::from_millis(250),
                Probe::Linux,
            )
            .await;

            let started = supervisor
                .start_service_with_env(service_id, exec_env)
                .await
                .unwrap();

            sqlx::query(
                "CREATE TRIGGER fail_leave_unknown
                 BEFORE UPDATE ON service_runs
                 WHEN NEW.state = 'unknown'
                 BEGIN
                     SELECT RAISE(ABORT, 'simulated unknown write failure');
                 END;",
            )
            .execute(store.pool())
            .await
            .unwrap();

            let CloseGate::RunFlow(modal_guard) =
                acquire_close_gate(&allow_close, &closing_prompt_open, Some(&dialogs), true)
            else {
                panic!("expected RunFlow");
            };

            let leave_failed_calls = AtomicUsize::new(0);
            let modal_locked_in_prompt = AtomicBool::new(false);
            let modal_locked_in_error_dialog = AtomicBool::new(false);
            let prompt_open_in_error_dialog = AtomicBool::new(false);

            run_close_request_flow(
                &supervisor,
                &allow_close,
                &closing_prompt_open,
                modal_guard,
                None,
                || panic!("window must not close when leave_running_on_exit fails"),
                async |active_count| {
                    assert_eq!(active_count, 1);
                    modal_locked_in_prompt
                        .store(dialogs.try_lock_modal().is_err(), Ordering::SeqCst);
                    ShutdownChoice::LeaveRunningAndQuit
                },
                async || panic!("unexpected stop failed dialog"),
                async |detail| {
                    assert!(!detail.is_empty());
                    modal_locked_in_error_dialog
                        .store(dialogs.try_lock_modal().is_err(), Ordering::SeqCst);
                    prompt_open_in_error_dialog
                        .store(closing_prompt_open.load(Ordering::SeqCst), Ordering::SeqCst);
                    leave_failed_calls.fetch_add(1, Ordering::SeqCst);
                },
            )
            .await;

            sqlx::query("DROP TRIGGER fail_leave_unknown")
                .execute(store.pool())
                .await
                .unwrap();

            assert_eq!(leave_failed_calls.load(Ordering::SeqCst), 1);
            assert!(modal_locked_in_prompt.load(Ordering::SeqCst));
            assert!(modal_locked_in_error_dialog.load(Ordering::SeqCst));
            assert!(prompt_open_in_error_dialog.load(Ordering::SeqCst));
            assert!(!allow_close.load(Ordering::SeqCst));
            assert!(!closing_prompt_open.load(Ordering::SeqCst));
            assert!(
                dialogs.try_lock_modal().is_ok(),
                "modal lock must be released once close error dialog finishes"
            );
            assert!(
                supervisor.has_active_runs(),
                "supervisor must retain active run ownership when recording unknown fails"
            );

            supervisor
                .stop_service(Uuid::parse_str(&started.run_id).unwrap())
                .await
                .unwrap();
        });
    }

    #[cfg(windows)]
    #[test]
    fn windows_close_gate_and_run_close_request_flow_enforce_three_way_shutdown_invariants() {
        use std::{
            ffi::OsString,
            fs,
            os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
            sync::atomic::AtomicUsize,
            time::Instant,
        };
        use tempfile::tempdir;
        use uuid::Uuid;
        use windows::Win32::{
            Foundation::HANDLE,
            System::Threading::{
                OpenProcess, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, TerminateProcess,
                WaitForSingleObject,
            },
        };

        use crate::{
            repositories::{
                services::{ServiceDefinitionInput, ServiceMutationResult, env::ExecutionEnv},
                settings::SettingsRepository,
            },
            services::tests_windows::compiled_test_helper_exe,
        };

        let dialogs = ProjectDialogs::default();
        let allow_close = AtomicBool::new(false);
        let closing_prompt_open = AtomicBool::new(false);

        // 1. Modal lock blocks CloseRequested without blocking git_status lock.
        let held_modal = dialogs.try_lock_modal().unwrap();
        assert!(dialogs.try_lock_git_status().is_ok());
        assert!(matches!(
            acquire_close_gate(&allow_close, &closing_prompt_open, Some(&dialogs), true),
            CloseGate::PreventClose
        ));
        drop(held_modal);

        let git_guard = dialogs.try_lock_git_status().unwrap();
        let CloseGate::RunFlow(Some(close_guard)) =
            acquire_close_gate(&allow_close, &closing_prompt_open, Some(&dialogs), true)
        else {
            panic!("expected RunFlow with modal guard");
        };
        assert!(closing_prompt_open.load(Ordering::SeqCst));
        assert!(dialogs.try_lock_modal().is_err());
        allow_close.store(true, Ordering::SeqCst);
        assert!(matches!(
            acquire_close_gate(&allow_close, &closing_prompt_open, Some(&dialogs), true),
            CloseGate::AllowClose
        ));
        allow_close.store(false, Ordering::SeqCst);
        closing_prompt_open.store(false, Ordering::SeqCst);
        drop(close_guard);
        drop(git_guard);

        async_runtime::block_on(async {
            let helper = compiled_test_helper_exe();
            let helper_dir = helper.parent().unwrap().as_os_str().to_owned();
            let mut vars = vec![(OsString::from("PATH"), helper_dir.clone())];
            if let Some(sysroot) = std::env::var_os("SYSTEMROOT") {
                vars.push((OsString::from("SYSTEMROOT"), sysroot));
            }
            let exec_env = ExecutionEnv {
                path_os: Some(helper_dir),
                vars,
            };

            let fixture = tempdir().unwrap();
            let app_data = fixture.path().join("app-data");
            let project_dir = fixture.path().join("proj");
            fs::create_dir(&project_dir).unwrap();

            let store = SettingsRepository::open(&app_data).await.unwrap();
            let (_, proj) = store.projects().register(project_dir).await.unwrap();
            let project_id: Uuid =
                serde_json::from_value(serde_json::to_value(proj).unwrap()["id"].clone()).unwrap();

            let ready_clean = fixture.path().join("clean-ready.txt");
            let ServiceMutationResult::Saved {
                definition: clean_def,
                ..
            } = store
                .services()
                .create_with_env_and_approval(
                    ServiceDefinitionInput {
                        project_id,
                        name: "Clean".into(),
                        executable: helper.to_str().unwrap().to_owned(),
                        args: vec![
                            "graceful-ctrl-c".into(),
                            ready_clean.to_str().unwrap().to_owned(),
                        ],
                        relative_cwd: String::new(),
                        health_url: None,
                        manifest_source: None,
                        manifest_script_name: None,
                        converted_from_script: None,
                    },
                    exec_env.clone(),
                    async |_| Ok(true),
                )
                .await
                .unwrap()
            else {
                panic!("expected saved Clean service");
            };
            let clean_id = Uuid::parse_str(&clean_def.id).unwrap();

            let ready_stubborn = fixture.path().join("stubborn-ready.txt");
            let ServiceMutationResult::Saved {
                definition: stubborn_def,
                ..
            } = store
                .services()
                .create_with_env_and_approval(
                    ServiceDefinitionInput {
                        project_id,
                        name: "Stubborn".into(),
                        executable: helper.to_str().unwrap().to_owned(),
                        args: vec![
                            "stubborn-tree".into(),
                            ready_stubborn.to_str().unwrap().to_owned(),
                        ],
                        relative_cwd: String::new(),
                        health_url: None,
                        manifest_source: None,
                        manifest_script_name: None,
                        converted_from_script: None,
                    },
                    exec_env.clone(),
                    async |_| Ok(true),
                )
                .await
                .unwrap()
            else {
                panic!("expected saved Stubborn service");
            };
            let stubborn_id = Uuid::parse_str(&stubborn_def.id).unwrap();

            let supervisor = ServiceSupervisor::open_for_test(
                &app_data,
                store.pool().clone(),
                Duration::from_millis(500),
                helper.to_path_buf(),
            )
            .await;

            // 2. Zero active runs closes immediately without prompting.
            let closed_zero = AtomicUsize::new(0);
            closing_prompt_open.store(true, Ordering::SeqCst);
            run_close_request_flow(
                &supervisor,
                &allow_close,
                &closing_prompt_open,
                None,
                || {
                    closed_zero.fetch_add(1, Ordering::SeqCst);
                    true
                },
                async |_| panic!("unexpected prompt on 0 active runs"),
                async || panic!("unexpected stop failed"),
                async |_| panic!("unexpected leave failed"),
            )
            .await;
            assert!(allow_close.load(Ordering::SeqCst));
            assert_eq!(closed_zero.load(Ordering::SeqCst), 1);
            allow_close.store(false, Ordering::SeqCst);
            closing_prompt_open.store(false, Ordering::SeqCst);
            supervisor.reopen_start_admission();

            // 3. Cancel keeps window open & reopens start admission; StopAndQuit stops Clean service.
            let _ = supervisor
                .start_service_with_env(clean_id, exec_env.clone())
                .await
                .unwrap();
            let wait = Instant::now() + Duration::from_secs(5);
            while !ready_clean.exists() && Instant::now() < wait {
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
            closing_prompt_open.store(true, Ordering::SeqCst);
            run_close_request_flow(
                &supervisor,
                &allow_close,
                &closing_prompt_open,
                None,
                || panic!("Cancel must not close window"),
                async |count| {
                    assert_eq!(count, 1);
                    ShutdownChoice::Cancel
                },
                async || panic!("unexpected stop failed"),
                async |_| panic!("unexpected leave failed"),
            )
            .await;
            assert!(!allow_close.load(Ordering::SeqCst));
            assert!(!closing_prompt_open.load(Ordering::SeqCst));
            assert_eq!(supervisor.active_run_count(), 1);

            let closed_stop = AtomicUsize::new(0);
            closing_prompt_open.store(true, Ordering::SeqCst);
            run_close_request_flow(
                &supervisor,
                &allow_close,
                &closing_prompt_open,
                None,
                || {
                    closed_stop.fetch_add(1, Ordering::SeqCst);
                    true
                },
                async |count| {
                    assert_eq!(count, 1);
                    ShutdownChoice::StopAndQuit
                },
                async || panic!("Clean service should stop within grace window"),
                async |_| panic!("unexpected leave failed"),
            )
            .await;
            assert!(allow_close.load(Ordering::SeqCst));
            assert_eq!(closed_stop.load(Ordering::SeqCst), 1);
            assert_eq!(supervisor.active_run_count(), 0);
            allow_close.store(false, Ordering::SeqCst);
            closing_prompt_open.store(false, Ordering::SeqCst);
            supervisor.reopen_start_admission();

            // 4. Stubborn run: StopAndQuit times out (keeps window open), SQLite failure during
            //    LeaveRunningAndQuit retains supervision while holding modal lock, then LeaveRunningAndQuit succeeds.
            let _ = supervisor
                .start_service_with_env(stubborn_id, exec_env.clone())
                .await
                .unwrap();
            let wait = Instant::now() + Duration::from_secs(5);
            while !ready_stubborn.exists() && Instant::now() < wait {
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
            let pids: Vec<u32> = fs::read_to_string(&ready_stubborn)
                .unwrap()
                .split_whitespace()
                .map(|s| s.parse::<u32>().unwrap())
                .collect();

            let stop_failed_calls = AtomicUsize::new(0);
            closing_prompt_open.store(true, Ordering::SeqCst);
            run_close_request_flow(
                &supervisor,
                &allow_close,
                &closing_prompt_open,
                None,
                || panic!("window must stay open when stop_all_on_shutdown times out"),
                async |count| {
                    assert_eq!(count, 1);
                    ShutdownChoice::StopAndQuit
                },
                async || {
                    stop_failed_calls.fetch_add(1, Ordering::SeqCst);
                },
                async |_| panic!("unexpected leave failed"),
            )
            .await;
            assert_eq!(stop_failed_calls.load(Ordering::SeqCst), 1);
            assert!(!allow_close.load(Ordering::SeqCst));
            assert!(!closing_prompt_open.load(Ordering::SeqCst));

            sqlx::query(
                "CREATE TRIGGER fail_win_leave_unknown
                 BEFORE UPDATE ON service_runs
                 WHEN NEW.state = 'unknown'
                 BEGIN
                     SELECT RAISE(ABORT, 'simulated unknown write failure');
                 END;",
            )
            .execute(store.pool())
            .await
            .unwrap();

            let CloseGate::RunFlow(modal_guard) =
                acquire_close_gate(&allow_close, &closing_prompt_open, Some(&dialogs), true)
            else {
                panic!("expected RunFlow");
            };
            let leave_failed_calls = AtomicUsize::new(0);
            let modal_held_in_err = AtomicBool::new(false);
            run_close_request_flow(
                &supervisor,
                &allow_close,
                &closing_prompt_open,
                modal_guard,
                || panic!("window must stay open when leave_running_on_exit fails"),
                async |count| {
                    assert_eq!(count, 1);
                    ShutdownChoice::LeaveRunningAndQuit
                },
                async || panic!("unexpected stop failed"),
                async |detail| {
                    assert!(!detail.is_empty());
                    modal_held_in_err.store(dialogs.try_lock_modal().is_err(), Ordering::SeqCst);
                    leave_failed_calls.fetch_add(1, Ordering::SeqCst);
                },
            )
            .await;

            sqlx::query("DROP TRIGGER fail_win_leave_unknown")
                .execute(store.pool())
                .await
                .unwrap();

            assert_eq!(leave_failed_calls.load(Ordering::SeqCst), 1);
            assert!(modal_held_in_err.load(Ordering::SeqCst));
            assert!(dialogs.try_lock_modal().is_ok());
            assert_eq!(supervisor.active_run_count(), 1);

            // Final clean LeaveRunningAndQuit detaches stubborn tree, then we terminate test PIDs.
            let closed_leave = AtomicUsize::new(0);
            closing_prompt_open.store(true, Ordering::SeqCst);
            run_close_request_flow(
                &supervisor,
                &allow_close,
                &closing_prompt_open,
                None,
                || {
                    closed_leave.fetch_add(1, Ordering::SeqCst);
                    true
                },
                async |_| ShutdownChoice::LeaveRunningAndQuit,
                async || panic!("unexpected stop failed"),
                async |err| panic!("unexpected leave failed: {err}"),
            )
            .await;
            assert!(allow_close.load(Ordering::SeqCst));
            assert_eq!(closed_leave.load(Ordering::SeqCst), 1);

            for pid in pids {
                if let Ok(raw) =
                    unsafe { OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, false, pid) }
                    && !raw.is_invalid()
                {
                    let h = unsafe { OwnedHandle::from_raw_handle(raw.0) };
                    unsafe {
                        let _ = TerminateProcess(HANDLE(h.as_raw_handle()), 1);
                        let _ = WaitForSingleObject(HANDLE(h.as_raw_handle()), 2_000);
                    }
                }
            }
        });
    }

    #[cfg(windows)]
    #[test]
    fn windows_profile_close_flow_coordinates_resume_cancel_and_owned_services_gate() {
        use std::{ffi::OsString, fs, sync::atomic::AtomicUsize, time::Instant};
        use tempfile::tempdir;
        use tokio::sync::{Notify, oneshot};
        use uuid::Uuid;

        use crate::{
            repositories::{
                profiles::{Action, Id, save as save_profile},
                services::{ServiceDefinitionInput, ServiceMutationResult, env::ExecutionEnv},
                settings::SettingsRepository,
            },
            services::tests_windows::compiled_test_helper_exe,
        };

        async_runtime::block_on(async {
            let helper = compiled_test_helper_exe();
            let helper_dir = helper.parent().unwrap().as_os_str().to_owned();
            let mut vars = vec![(OsString::from("PATH"), helper_dir.clone())];
            if let Some(sysroot) = std::env::var_os("SYSTEMROOT") {
                vars.push((OsString::from("SYSTEMROOT"), sysroot));
            }
            let exec_env = ExecutionEnv {
                path_os: Some(helper_dir),
                vars,
            };

            let fixture = tempdir().unwrap();
            let app_data = fixture.path().join("app-data");
            let project_dir = fixture.path().join("proj");
            fs::create_dir(&project_dir).unwrap();

            let store = SettingsRepository::open(&app_data).await.unwrap();
            let (_, proj) = store.projects().register(project_dir).await.unwrap();
            let project_id: Uuid =
                serde_json::from_value(serde_json::to_value(proj).unwrap()["id"].clone()).unwrap();

            let ready1 = fixture.path().join("close-step1.txt");
            let ready2 = fixture.path().join("close-step2.txt");
            let mut svc_ids = Vec::new();
            for (name, marker) in [("Close One", &ready1), ("Close Two", &ready2)] {
                let ServiceMutationResult::Saved { definition, .. } = store
                    .services()
                    .create_with_env_and_approval(
                        ServiceDefinitionInput {
                            project_id,
                            name: name.into(),
                            executable: helper.to_str().unwrap().to_owned(),
                            args: vec![
                                "graceful-ctrl-c".into(),
                                marker.to_str().unwrap().to_owned(),
                            ],
                            relative_cwd: String::new(),
                            health_url: None,
                            manifest_source: None,
                            manifest_script_name: None,
                            converted_from_script: None,
                        },
                        exec_env.clone(),
                        async |_| Ok(true),
                    )
                    .await
                    .unwrap()
                else {
                    panic!("expected saved service definition");
                };
                svc_ids.push(Uuid::parse_str(&definition.id).unwrap());
            }

            let profile = save_profile(
                store.pool(),
                None,
                "Close Gate".into(),
                vec![
                    Action::StartOwnedService {
                        service_id: Id(svc_ids[0]),
                    },
                    Action::StartOwnedService {
                        service_id: Id(svc_ids[1]),
                    },
                ],
            )
            .await
            .unwrap();

            let supervisor = ServiceSupervisor::open_for_test(
                &app_data,
                store.pool().clone(),
                Duration::from_millis(500),
                helper.to_path_buf(),
            )
            .await;

            // Branch A: Keep app open -> pauses pending step 2 during prompt, reopens and runs step 2.
            let dialogs = ProjectDialogs::default();
            let allow_close = AtomicBool::new(false);
            let closing_prompt_open = AtomicBool::new(false);
            let runner = Arc::new(ProfileRunner::new());
            let run_a = runner.begin_test_run(
                profile.clone(),
                vec!["Close One".into(), "Close Two".into()],
            );
            let (step1_started_tx, step1_started_rx) = oneshot::channel::<()>();
            let step1_started_tx = Arc::new(tokio::sync::Mutex::new(Some(step1_started_tx)));
            let step1_release = Arc::new(Notify::new());
            let step1_release_bg = Arc::clone(&step1_release);
            let runner_bg = Arc::clone(&runner);
            let sup_bg = supervisor.clone();
            let env_bg = exec_env.clone();
            let svc_ids_a = svc_ids.clone();
            let drive_a = tokio::spawn(async move {
                runner_bg
                    .drive_test(
                        run_a,
                        vec![(0usize, svc_ids_a[0]), (1usize, svc_ids_a[1])],
                        |(idx, id)| {
                            let sup = sup_bg.clone();
                            let env = env_bg.clone();
                            let started = Arc::clone(&step1_started_tx);
                            let release = Arc::clone(&step1_release_bg);
                            async move {
                                let started_run =
                                    sup.start_service_with_env(id, env).await.unwrap();
                                if idx == 0 {
                                    if let Some(tx) = started.lock().await.take() {
                                        let _ = tx.send(());
                                    }
                                    release.notified().await;
                                }
                                Some(started_run.run_id)
                            }
                        },
                    )
                    .await;
            });
            step1_started_rx.await.unwrap();

            let CloseGate::RunFlow(modal_guard) =
                acquire_close_gate(&allow_close, &closing_prompt_open, Some(&dialogs), true)
            else {
                panic!("expected RunFlow");
            };
            let modal_held = AtomicBool::new(false);
            run_window_close_flow(
                Some(&runner),
                Duration::from_secs(5),
                &supervisor,
                &allow_close,
                &closing_prompt_open,
                modal_guard,
                async || {
                    modal_held.store(dialogs.try_lock_modal().is_err(), Ordering::SeqCst);
                    step1_release.notify_one();
                    // Give step 1 time to settle while step 2 remains parked on `closing = true`.
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    let mid = runner.snapshot_json(run_a).unwrap();
                    assert_eq!(mid["steps"][0]["state"], "succeeded");
                    assert_eq!(mid["steps"][1]["state"], "pending");
                    false // Keep app open
                },
                async || panic!("Keep app open must not trigger stalled alert"),
                || panic!("Keep app open must not close window"),
                async |_| panic!("Keep app open must not enter services close prompt"),
                async || panic!("unexpected stop failed"),
                async |_| panic!("unexpected leave failed"),
            )
            .await;

            assert!(modal_held.load(Ordering::SeqCst));
            assert!(!allow_close.load(Ordering::SeqCst));
            assert!(!closing_prompt_open.load(Ordering::SeqCst));
            assert!(dialogs.try_lock_modal().is_ok());

            drive_a.await.unwrap();
            runner.wait_idle().await;
            let snap_a = runner.snapshot_json(run_a).unwrap();
            assert_eq!(snap_a["state"], "succeeded");
            assert_eq!(snap_a["steps"][0]["state"], "succeeded");
            assert_eq!(snap_a["steps"][1]["state"], "succeeded");
            for marker in [&ready1, &ready2] {
                let wait = Instant::now() + Duration::from_secs(5);
                while !marker.exists() && Instant::now() < wait {
                    tokio::time::sleep(Duration::from_millis(15)).await;
                }
                assert!(marker.exists());
            }
            assert!(supervisor.stop_all_on_shutdown().await);
            supervisor.reopen_start_admission();
            let _ = fs::remove_file(&ready1);
            let _ = fs::remove_file(&ready2);

            // Branch B: Cancel profile and continue quitting -> skips step 2 and transitions into Owned Services close gate.
            let run_b = runner.begin_test_run(
                profile.clone(),
                vec!["Close One".into(), "Close Two".into()],
            );
            let (b_started_tx, b_started_rx) = oneshot::channel::<()>();
            let b_started_tx = Arc::new(tokio::sync::Mutex::new(Some(b_started_tx)));
            let b_release = Arc::new(Notify::new());
            let b_release_bg = Arc::clone(&b_release);
            let runner_bg = Arc::clone(&runner);
            let sup_bg = supervisor.clone();
            let env_bg = exec_env.clone();
            let drive_b = tokio::spawn(async move {
                runner_bg
                    .drive_test(
                        run_b,
                        vec![(0usize, svc_ids[0]), (1usize, svc_ids[1])],
                        |(idx, id)| {
                            let sup = sup_bg.clone();
                            let env = env_bg.clone();
                            let started = Arc::clone(&b_started_tx);
                            let release = Arc::clone(&b_release_bg);
                            async move {
                                assert_eq!(
                                    idx, 0,
                                    "step 2 must never execute when cancelled for close"
                                );
                                let started_run =
                                    sup.start_service_with_env(id, env).await.unwrap();
                                if let Some(tx) = started.lock().await.take() {
                                    let _ = tx.send(());
                                }
                                release.notified().await;
                                Some(started_run.run_id)
                            }
                        },
                    )
                    .await;
            });
            b_started_rx.await.unwrap();
            let wait = Instant::now() + Duration::from_secs(5);
            while !ready1.exists() && Instant::now() < wait {
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
            assert!(ready1.exists());

            let CloseGate::RunFlow(modal_guard) =
                acquire_close_gate(&allow_close, &closing_prompt_open, Some(&dialogs), true)
            else {
                panic!("expected RunFlow");
            };
            let closed_calls = AtomicUsize::new(0);
            let service_prompt_count = AtomicUsize::new(0);
            run_window_close_flow(
                Some(&runner),
                Duration::from_secs(5),
                &supervisor,
                &allow_close,
                &closing_prompt_open,
                modal_guard,
                async || {
                    b_release.notify_one();
                    true // Cancel profile and continue quitting
                },
                async || panic!("step 1 should settle within 5s"),
                || {
                    closed_calls.fetch_add(1, Ordering::SeqCst);
                    true
                },
                async |active_count| {
                    service_prompt_count.store(active_count, Ordering::SeqCst);
                    ShutdownChoice::StopAndQuit
                },
                async || panic!("Close One service should stop cleanly"),
                async |_| panic!("unexpected leave failed"),
            )
            .await;

            drive_b.await.unwrap();
            let snap_b = runner.snapshot_json(run_b).unwrap();
            assert_eq!(snap_b["state"], "cancelled");
            assert_eq!(snap_b["steps"][0]["state"], "succeeded");
            assert_eq!(snap_b["steps"][1]["state"], "skipped");
            assert!(
                !ready2.exists(),
                "step 2 must not spawn after cancel for close"
            );
            assert_eq!(service_prompt_count.load(Ordering::SeqCst), 1);
            assert_eq!(closed_calls.load(Ordering::SeqCst), 1);
            assert!(allow_close.load(Ordering::SeqCst));
            assert_eq!(supervisor.active_run_count(), 0);

            // Branch C: Stalled step times out -> shows stalled warning, reopens runner, keeps app open.
            allow_close.store(false, Ordering::SeqCst);
            closing_prompt_open.store(false, Ordering::SeqCst);
            supervisor.reopen_start_admission();
            runner.reopen();

            let run_c =
                runner.begin_test_run(profile, vec!["Close One".into(), "Close Two".into()]);
            let (c_started_tx, c_started_rx) = oneshot::channel::<()>();
            let c_started_tx = Arc::new(tokio::sync::Mutex::new(Some(c_started_tx)));
            let c_release = Arc::new(Notify::new());
            let c_release_bg = Arc::clone(&c_release);
            let runner_bg = Arc::clone(&runner);
            let drive_c = tokio::spawn(async move {
                runner_bg
                    .drive_test(run_c, vec![0usize, 1usize], |idx| {
                        let started = Arc::clone(&c_started_tx);
                        let release = Arc::clone(&c_release_bg);
                        async move {
                            if idx == 0 {
                                if let Some(tx) = started.lock().await.take() {
                                    let _ = tx.send(());
                                }
                                release.notified().await;
                            }
                            None
                        }
                    })
                    .await;
            });
            c_started_rx.await.unwrap();

            let CloseGate::RunFlow(modal_guard) =
                acquire_close_gate(&allow_close, &closing_prompt_open, Some(&dialogs), true)
            else {
                panic!("expected RunFlow");
            };
            let stalled_calls = AtomicUsize::new(0);
            let stalled_modal_held = AtomicBool::new(false);
            run_window_close_flow(
                Some(&runner),
                Duration::from_millis(80),
                &supervisor,
                &allow_close,
                &closing_prompt_open,
                modal_guard,
                async || true,
                async || {
                    stalled_modal_held.store(dialogs.try_lock_modal().is_err(), Ordering::SeqCst);
                    stalled_calls.fetch_add(1, Ordering::SeqCst);
                },
                || panic!("stalled profile must keep window open"),
                async |_| panic!("stalled profile must not enter services close prompt"),
                async || panic!("unexpected stop failed"),
                async |_| panic!("unexpected leave failed"),
            )
            .await;

            assert_eq!(stalled_calls.load(Ordering::SeqCst), 1);
            assert!(stalled_modal_held.load(Ordering::SeqCst));
            assert!(!allow_close.load(Ordering::SeqCst));
            assert!(!closing_prompt_open.load(Ordering::SeqCst));
            assert!(dialogs.try_lock_modal().is_ok());

            c_release.notify_one();
            drive_c.await.unwrap();
            runner.wait_idle().await;
            let snap_c = runner.snapshot_json(run_c).unwrap();
            assert_eq!(snap_c["state"], "cancelled");
        });
    }
}
