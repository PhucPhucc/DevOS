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
                if !supervisor.begin_close_check().await {
                    allow_close.store(true, Ordering::SeqCst);
                    let _ = window_for_prompt.close();
                    return;
                }
                let active_count = supervisor.active_run_count();
                let choice =
                    prompt_close_with_running_services(&window_for_prompt, active_count).await;
                match choice {
                    ShutdownChoice::StopAndQuit => {
                        if supervisor.stop_all_on_shutdown().await {
                            allow_close.store(true, Ordering::SeqCst);
                            let _ = window_for_prompt.close();
                        } else {
                            supervisor.reopen_start_admission();
                            closing_prompt_open.store(false, Ordering::SeqCst);
                        }
                    }
                    ShutdownChoice::LeaveRunningAndQuit => {
                        match supervisor.leave_running_on_exit().await {
                            Ok(()) => {
                                allow_close.store(true, Ordering::SeqCst);
                                let _ = window_for_prompt.close();
                            }
                            Err(err) => {
                                supervisor.reopen_start_admission();
                                closing_prompt_open.store(false, Ordering::SeqCst);
                                show_leave_running_failed_dialog(
                                    &window_for_prompt,
                                    &err.to_string(),
                                )
                                .await;
                            }
                        }
                    }
                    ShutdownChoice::Cancel => {
                        supervisor.reopen_start_admission();
                        closing_prompt_open.store(false, Ordering::SeqCst);
                    }
                }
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
            let plural = if active_count == 1 {
                "1 owned service is still active."
            } else {
                "Owned services are still active."
            };
            let description = format!(
                "{plural} Active runs: {active_count}.\n\nStopping services sends SIGTERM to each service process group (5-second timeout). Leaving them running marks their DevOS state unknown while keeping them alive outside DevOS."
            );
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
            dialog.add_button("Leave running & quit", ResponseType::Other(LEAVE_RUNNING_ID));
            dialog.add_button("Stop services & quit", ResponseType::Other(STOP_AND_QUIT_ID));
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
}
