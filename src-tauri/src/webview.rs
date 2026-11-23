use std::time::Duration;

use gtk::prelude::WidgetExt;
use tauri::{
    App, Manager, Runtime, Url, WebviewWindowBuilder, WindowEvent, async_runtime,
    webview::{NewWindowResponse, PageLoadEvent},
};

use crate::{listeners::Listeners, metrics::Metrics};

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
    window.on_window_event(move |event| {
        if matches!(event, WindowEvent::Focused(false))
            && let Some(listeners) = &listeners
        {
            listeners.mark_inactive();
        }
    });

    async_runtime::spawn(async move {
        let _ = tokio::time::timeout(MAIN_WINDOW_LOAD_TIMEOUT, page_load.recv()).await;
        if window.show().is_err() {
            eprintln!("DevOS could not show its main window.");
        }
    });

    Ok(())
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
