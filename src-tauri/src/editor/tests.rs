use std::{
    fs,
    path::Path,
    thread,
    time::{Duration, Instant},
};

use tempfile::tempdir;

use super::*;

fn entry(directory: &Path, name: &str, contents: &str) -> AppInfo {
    let path = directory.join(format!("{name}.desktop"));
    fs::write(
        &path,
        format!("[Desktop Entry]\nType=Application\nName={name}\n{contents}\n"),
    )
    .unwrap();
    DesktopAppInfo::from_filename(path).unwrap().upcast()
}

#[test]
fn catalog_prioritizes_categories_deduplicates_and_refuses_unlisted_apps() {
    let fixture = tempdir().unwrap();
    let directory = fixture.path();
    let ide = entry(
        directory,
        "IDE",
        "Categories=Development;IDE;\nExec=/usr/bin/true %U",
    );
    let text = entry(
        directory,
        "Text",
        "Categories=TextEditor;\nExec=/usr/bin/true",
    );
    let folder = entry(
        directory,
        "Folder",
        "MimeType=inode/directory;\nExec=/usr/bin/true %U",
    );
    let fallback = entry(directory, "Fallback", "Exec=/usr/bin/true %f");
    let no_display = entry(
        directory,
        "Private",
        "NoDisplay=true\nCategories=IDE;\nExec=/usr/bin/true %f",
    );
    let hidden = entry(
        directory,
        "Hidden",
        "Hidden=true\nCategories=IDE;\nExec=/usr/bin/true %f",
    );
    let no_operand = entry(directory, "NoOperand", "Exec=/usr/bin/true");
    let catalog = AppCatalog::from_apps(
        vec![ide.clone(), folder.clone()],
        vec![fallback, folder, ide, no_display, hidden, no_operand, text],
    );

    for id in [
        "forged.desktop",
        "Private.desktop",
        "Hidden.desktop",
        "NoOperand.desktop",
        "/usr/bin/true",
    ] {
        assert!(catalog.resolve(id).is_none(), "{id}");
    }
    let found: Vec<_> = catalog
        .into_entries()
        .into_iter()
        .map(|app| (app.id, app.group))
        .collect();
    assert_eq!(
        found,
        [
            ("IDE.desktop".into(), AppGroup::Editors),
            ("Text.desktop".into(), AppGroup::Editors),
            ("Folder.desktop".into(), AppGroup::FolderHandlers),
            ("Fallback.desktop".into(), AppGroup::AllApplications),
        ]
    );
}

#[test]
fn gio_passes_an_option_like_folder_as_one_absolute_argument() {
    let fixture = tempdir().unwrap();
    let folder = fixture.path().join("--help");
    fs::create_dir(&folder).unwrap();
    let result = fixture.path().join("argv.json");
    let probe = fixture.path().join("argv.py");
    fs::write(
        &probe,
        format!(
            "import json, sys\nwith open({:?}, 'w') as output:\n    json.dump(sys.argv[1:], output)\n",
            result.to_str().unwrap()
        ),
    )
    .unwrap();
    let app = entry(
        fixture.path(),
        "Argument probe",
        &format!("Exec=/usr/bin/python3 {} %f", probe.display()),
    );
    open_folder(&app, &folder, None).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    let arguments = loop {
        if let Ok(data) = fs::read(&result)
            && let Ok(arguments) = serde_json::from_slice::<Vec<String>>(&data)
        {
            break arguments;
        }
        assert!(Instant::now() < deadline, "GIO fixture returned no argv");
        thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(arguments, [folder.to_str().unwrap()]);
}
