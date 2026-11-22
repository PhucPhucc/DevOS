fn main() {
    let context = tauri::generate_context!();

    assert_eq!(
        context.config().identifier.ends_with(".dev"),
        cfg!(dev),
        "Use `bun run tauri:dev` for development and the production identifier for desktop builds."
    );

    tauri::Builder::default()
        .run(context)
        .expect("Failed to run the DevOS desktop application");
}
