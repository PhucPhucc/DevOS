#![cfg_attr(
    all(not(debug_assertions), target_os = "windows"),
    windows_subsystem = "windows"
)]

use std::process::ExitCode;

#[cfg(target_os = "linux")]
use devos::services::shim;
use devos::{
    commands, git_status,
    repositories::settings::{SettingsError, SettingsRepository, storage_path},
    services::ServiceSupervisor,
    webview,
};
use tauri::Manager;

#[cfg(windows)]
fn is_elevated_admin() -> bool {
    use std::mem::size_of;
    use windows::Win32::{
        Foundation::{CloseHandle, HANDLE},
        Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation},
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };

    // SAFETY: Standard Win32 process token query against the current pseudo-handle.
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION::default();
        let mut returned = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some((&mut elevation as *mut TOKEN_ELEVATION).cast()),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && elevation.TokenIsElevated != 0
    }
}

fn main() -> ExitCode {
    if git_status::is_worker_request(std::env::args_os()) {
        if git_status::parse_worker_request(std::env::args_os()).is_none() {
            return ExitCode::FAILURE;
        }
        #[cfg(target_os = "linux")]
        {
            // SAFETY: This is the first action of a fresh single-threaded worker, before GTK or
            // any runtime threads. No Rust objects own inherited descriptors >= 3.
            let descriptors_closed = unsafe { shim::close_extra_fds_from(3) };
            return git_status::run_worker(descriptors_closed);
        }
        #[cfg(windows)]
        {
            if is_elevated_admin() {
                return ExitCode::FAILURE;
            }
            return git_status::run_worker();
        }
    }

    #[cfg(target_os = "linux")]
    if shim::is_shim_request(std::env::args_os()) {
        let Some(request) = shim::parse_shim_request(std::env::args_os()) else {
            return ExitCode::FAILURE;
        };
        // SAFETY: First action of the single-threaded per-run service shim before GTK or runtime
        // threads. Only descriptors 0..=2 (stdio) and 3..=11 (shim control, cwd, env, and log
        // capture/drain pipes; SHIM_FIRST_CLOSED_FD = 12) may survive self-exec, and no Rust
        // objects own descriptors >= 3 yet.
        let descriptors_closed = unsafe { shim::close_extra_fds_from(shim::SHIM_FIRST_CLOSED_FD) };
        return unsafe { shim::run_shim(request, descriptors_closed) };
    }

    #[cfg(windows)]
    {
        if devos::services::shim::is_shim_request(std::env::args_os()) {
            if is_elevated_admin() {
                return ExitCode::FAILURE;
            }
            let Some(request) = devos::services::shim::parse_shim_request(std::env::args_os())
            else {
                return ExitCode::FAILURE;
            };
            return devos::services::shim::run_shim(request);
        }
        if is_elevated_admin() {
            eprintln!(
                "DevOS security error: run DevOS as a standard user without Administrator elevation."
            );
            return ExitCode::FAILURE;
        }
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
            let storage_ready = app_data_dir
                .as_ref()
                .is_ok_and(|directory| storage_path::ensure_storage_dir(directory).is_ok());
            let handle = app.handle().clone();

            tauri::async_runtime::spawn(async move {
                let storage = match app_data_dir {
                    Ok(directory) => {
                        let profile_lock =
                            ServiceSupervisor::acquire_profile_lock(&directory).await;
                        let repository_result = if profile_lock.is_held_by_other() {
                            SettingsRepository::open_secondary(&directory).await
                        } else {
                            SettingsRepository::open(&directory).await
                        };
                        match repository_result {
                            Ok(repository) => {
                                let supervisor = ServiceSupervisor::open_with_profile_lock(
                                    profile_lock,
                                    repository.pool().clone(),
                                )
                                .await;
                                handle.manage(supervisor);
                                Ok(repository)
                            }
                            Err(error) => Err(error),
                        }
                    }
                    Err(error) => Err(SettingsError::ResolvePath(error)),
                };

                if let Err(ref error) = storage {
                    eprintln!(
                        "DevOS settings storage could not be initialized: {}.",
                        error.startup_diagnostic()
                    );
                }
                handle.manage(storage);
            });

            webview::build_main_window(app, storage_ready)?;
            Ok(())
        })
        .run(context)
        .expect("Failed to run the DevOS desktop application");

    ExitCode::SUCCESS
}
