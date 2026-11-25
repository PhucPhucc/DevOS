use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use gtk::{
    ButtonsType, MessageDialog, MessageType, ResponseType,
    prelude::{DialogExt, GtkWindowExt, WidgetExt},
};
use tauri::{
    App, Manager, Runtime, Url, WebviewWindowBuilder, WindowEvent, async_runtime,
    webview::{NewWindowResponse, PageLoadEvent},
};

use crate::{listeners::Listeners, metrics::Metrics, services::ServiceSupervisor};

pub(crate) const MAIN_WEBVIEW: &str = "main";
const MAIN_WINDOW_LOAD_TIMEOUT: Duration = Duration::from_millis(2500);

pub fn build_main_window<R: Runtime>(app: &App<R>) -> tauri::Result<()> {
    let config = app
        .config()
        .app
        .windows
        .iter()
        .find(|window| window.label == MAIN_WEBVIEW)
        .ok_or(tauri::Error::WindowNotFound)?;

    let (loaded, mut page_load) = async_runtime::channel(1);
    let window = WebviewWindowBuilder::from_config(app, config)?
        .on_navigation(|url| allows_navigation(url, cfg!(dev)))
        .on_new_window(|_, _| NewWindowResponse::Deny)
        .on_page_load(move |_, page| {
            if page.event() == PageLoadEvent::Finished && allows_navigation(page.url(), cfg!(dev)) {
                let _ = loaded.try_send(());
            }
        })
        .build()?;

    if let Some(metrics) = app.try_state::<Metrics>() {
        let metrics = metrics.inner().clone();
        window.with_webview(move |platform| {
            let widget = platform.inner();
            if !widget.is_mapped() {
                metrics.mark_unmapped();
            }
            let on_map = metrics.clone();
            widget.connect_map(move |_| on_map.mark_mapped());
            widget.connect_unmap(move |_| metrics.mark_unmapped());
        })?;
    }
    let listeners = app
        .try_state::<Listeners>()
        .map(|state| state.inner().clone());
    let allow_close = Arc::new(AtomicBool::new(false));
    let closing_prompt_open = Arc::new(AtomicBool::new(false));
    let close_window = window.clone();
    window.on_window_event(move |event| match event {
        WindowEvent::Focused(false) => {
            if let Some(listeners) = &listeners {
                listeners.mark_inactive();
            }
        }
        WindowEvent::CloseRequested { api, .. } => {
            if allow_close.load(Ordering::SeqCst) {
                return;
            }
            let Some(supervisor) = close_window.app_handle().try_state::<ServiceSupervisor>()
            else {
                return;
            };
            api.prevent_close();
            if closing_prompt_open.swap(true, Ordering::SeqCst) {
                return;
            }
            let supervisor = supervisor.inner().clone();
            let window_for_prompt = close_window.clone();
            let allow_close = Arc::clone(&allow_close);
            let closing_prompt_open = Arc::clone(&closing_prompt_open);
            async_runtime::spawn(async move {
                let win_close = window_for_prompt.clone();
                let win_prompt = window_for_prompt.clone();
                let win_stop_err = window_for_prompt.clone();
                let win_leave_err = window_for_prompt.clone();
                run_close_request_flow(
                    &supervisor,
                    &allow_close,
                    &closing_prompt_open,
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
    });

    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ShutdownChoice {
    StopAndQuit,
    LeaveRunningAndQuit,
    Cancel,
}

async fn run_close_request_flow(
    supervisor: &ServiceSupervisor,
    allow_close: &AtomicBool,
    closing_prompt_open: &AtomicBool,
    close_window: impl FnOnce() -> bool,
    prompt_choice: impl AsyncFnOnce(usize) -> ShutdownChoice,
    on_stop_failed: impl AsyncFnOnce(),
    on_leave_failed: impl AsyncFnOnce(String),
) {
    let active_count = supervisor.begin_close_check().await;
    if active_count == 0 {
        allow_close.store(true, Ordering::SeqCst);
        if !close_window() {
            allow_close.store(false, Ordering::SeqCst);
            closing_prompt_open.store(false, Ordering::SeqCst);
        }
        return;
    }
    match prompt_choice(active_count).await {
        ShutdownChoice::StopAndQuit => {
            if supervisor.stop_all_on_shutdown().await {
                allow_close.store(true, Ordering::SeqCst);
                if !close_window() {
                    allow_close.store(false, Ordering::SeqCst);
                    closing_prompt_open.store(false, Ordering::SeqCst);
                }
            } else {
                supervisor.reopen_start_admission();
                on_stop_failed().await;
                closing_prompt_open.store(false, Ordering::SeqCst);
            }
        }
        ShutdownChoice::LeaveRunningAndQuit => match supervisor.leave_running_on_exit().await {
            Ok(()) => {
                allow_close.store(true, Ordering::SeqCst);
                if !close_window() {
                    allow_close.store(false, Ordering::SeqCst);
                    closing_prompt_open.store(false, Ordering::SeqCst);
                }
            }
            Err(err) => {
                supervisor.reopen_start_admission();
                on_leave_failed(err.to_string()).await;
                closing_prompt_open.store(false, Ordering::SeqCst);
            }
        },
        ShutdownChoice::Cancel => {
            supervisor.reopen_start_admission();
            closing_prompt_open.store(false, Ordering::SeqCst);
        }
    }
}

fn format_close_prompt_description(active_count: usize) -> String {
    let count = active_count.max(1);
    let plural = if count == 1 {
        "1 owned service is still active."
    } else {
        "Owned services are still active."
    };
    format!(
        "{plural} Active runs: {count}.\n\nStopping services sends SIGTERM to each service process group (5-second timeout). Leaving them running marks their DevOS state unknown while keeping them alive outside DevOS."
    )
}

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
                .title("Running services")
                .text("Stop running services before quitting?")
                .secondary_text(description)
                .build();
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
                    .title("Services still running")
                    .text("DevOS stayed open because services did not stop in time")
                    .secondary_text(
                        "One or more owned services did not exit within the 5-second SIGTERM timeout or could not be signaled. Open Services to Force stop stubborn runs, or close again and choose Leave running & quit.",
                    )
                    .build();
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
                    .title("Could not release running services")
                    .text("DevOS stayed open to keep supervision")
                    .secondary_text(format!(
                        "DevOS could not record running services as unknown in local storage ({detail}). Ownership was retained and the window remains open."
                    ))
                    .build();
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
    let expected = if development {
        ("http", Some("127.0.0.1"), Some(1420))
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
        let pairs = [
            ("tauri://localhost/settings#appearance", false, true),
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
        for (url, dev, allowed) in pairs {
            assert_eq!(
                allows_navigation(&Url::parse(url).unwrap(), dev),
                allowed,
                "{url} (dev={dev})"
            );
        }
    }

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

            let clean_bin = bin_dir.join("clean.sh");
            fs::write(&clean_bin, "#!/bin/sh\nexec sleep 30\n").unwrap();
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

            // 1. Zero active runs closes immediately without invoking prompt.
            let allow_close = AtomicBool::new(false);
            let closing_prompt_open = AtomicBool::new(true);
            let closed_calls = AtomicUsize::new(0);
            let prompt_calls = AtomicUsize::new(0);
            run_close_request_flow(
                &supervisor,
                &allow_close,
                &closing_prompt_open,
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
}
