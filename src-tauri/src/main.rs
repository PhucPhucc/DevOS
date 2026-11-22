use std::process::ExitCode;

use devos::repositories::settings::{SettingsError, SettingsRepository};
use tauri::Manager;

fn main() -> ExitCode {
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

    tauri::Builder::default()
        .setup(|app| {
            let app_data_dir = app.path().app_local_data_dir();
            let handle = app.handle().clone();

            tauri::async_runtime::spawn(async move {
                let storage = match app_data_dir {
                    Ok(directory) => SettingsRepository::open(&directory).await,
                    Err(error) => Err(SettingsError::ResolvePath(error)),
                };

                if storage.is_err() {
                    eprintln!("DevOS settings storage could not be initialized.");
                }
                handle.manage(storage);
            });

            Ok(())
        })
        .run(context)
        .expect("Failed to run the DevOS desktop application");

    ExitCode::SUCCESS
}
