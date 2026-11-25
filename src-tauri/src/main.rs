use std::process::ExitCode;

use devos::{
    commands, git_status,
    repositories::settings::{SettingsError, SettingsRepository},
    services::{ServiceSupervisor, shim},
    webview,
};
use tauri::Manager;

fn main() -> ExitCode {
    if git_status::is_worker_request(std::env::args_os()) {
        // SAFETY: This is the first action of a fresh worker, before GTK or
        // any runtime threads. No Rust objects own inherited descriptors > 2.
        let descriptors_closed = unsafe { libc::close_range(3, u32::MAX, 0) } == 0;
        return git_status::run_worker(descriptors_closed);
    }

    if let Some(request) = shim::parse_shim_request(std::env::args_os()) {
        // SAFETY: First action of the per-run service shim before GTK or runtime threads.
        // Only descriptors 0..=2 (stdio) and 3..=11 (shim control, cwd, env, and log capture/drain pipes; SHIM_FIRST_CLOSED_FD = 12) may survive self-exec.
        let descriptors_closed = shim::close_extra_fds_from(shim::SHIM_FIRST_CLOSED_FD);
        return shim::run_shim(request, descriptors_closed);
    }

    let context = tauri::generate_context!();

    if context.config().identifier.ends_with(".dev") != cfg!(dev) {
        if cfg!(dev) {
            eprintln!(
                "DevOS configuration error: development requires a .dev identifier. Run `bun run tauri:dev`."
            );
        } else {
            eprintln!(
                "DevOS configuration error: release builds require the production identifier without .dev. Rebuild without the development configuration."
            );
        }
        return ExitCode::FAILURE;
    }

    commands::register(tauri::Builder::default())
        .setup(|app| {
            let app_data_dir = app.path().app_local_data_dir();
            let handle = app.handle().clone();

            tauri::async_runtime::spawn(async move {
                let storage = match app_data_dir {
                    Ok(directory) => match SettingsRepository::open(&directory).await {
                        Ok(repository) => {
                            let supervisor =
                                ServiceSupervisor::open(&directory, repository.pool().clone())
                                    .await;
                            handle.manage(supervisor);
                            Ok(repository)
                        }
                        Err(error) => Err(error),
                    },
                    Err(error) => Err(SettingsError::ResolvePath(error)),
                };

                if storage.is_err() {
                    eprintln!("DevOS settings storage could not be initialized.");
                }
                handle.manage(storage);
            });

            webview::build_main_window(app)?;
            Ok(())
        })
        .run(context)
        .expect("Failed to run the DevOS desktop application");

    ExitCode::SUCCESS
}
