use std::{collections::HashSet, path::Path};

use gtk::gio::{AppInfo, AppLaunchContext, DesktopAppInfo, File, glib, prelude::*};
use serde::Serialize;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "camelCase")]
enum AppGroup {
    Editors,
    FolderHandlers,
    AllApplications,
}

#[derive(Serialize)]
pub(crate) struct EditorApp {
    id: String,
    name: String,
    group: AppGroup,
}

pub(crate) struct AppCatalog(Vec<(EditorApp, AppInfo)>);

impl AppCatalog {
    pub(crate) fn installed() -> Self {
        Self::from_apps(AppInfo::all_for_type("inode/directory"), AppInfo::all())
    }

    fn from_apps(folder_handlers: Vec<AppInfo>, apps: Vec<AppInfo>) -> Self {
        let folder_ids: HashSet<_> = folder_handlers.iter().filter_map(AppInfoExt::id).collect();
        let mut seen = HashSet::new();
        let mut candidates: Vec<_> = apps
            .into_iter()
            .chain(folder_handlers)
            .filter_map(|app| {
                let id = app.id()?;
                let is_folder_handler = folder_ids.contains(&id);
                let desktop = app.downcast_ref::<DesktopAppInfo>()?;
                if desktop.is_hidden() || !app.should_show() {
                    return None;
                }

                let is_editor = desktop.categories().is_some_and(|categories| {
                    categories
                        .split(';')
                        .any(|entry| matches!(entry, "IDE" | "TextEditor" | "Development"))
                });
                let group = if is_editor {
                    AppGroup::Editors
                } else if is_folder_handler {
                    AppGroup::FolderHandlers
                } else if app.supports_files() || app.supports_uris() {
                    AppGroup::AllApplications
                } else {
                    return None;
                };
                if !seen.insert(id.clone()) {
                    return None;
                }
                let entry = EditorApp {
                    id: id.to_string(),
                    name: app.display_name().to_string(),
                    group,
                };
                Some((entry, app))
            })
            .collect();
        candidates.sort_by_cached_key(|(entry, _)| {
            (entry.group, entry.name.to_lowercase(), entry.id.clone())
        });
        Self(candidates)
    }

    pub(crate) fn resolve(&self, id: &str) -> Option<&AppInfo> {
        self.0
            .iter()
            .find_map(|(entry, app)| (entry.id == id).then_some(app))
    }

    pub(crate) fn into_entries(self) -> Vec<EditorApp> {
        self.0.into_iter().map(|(entry, _)| entry).collect()
    }
}

pub(crate) fn open_folder(
    app: &AppInfo,
    path: &Path,
    context: Option<&AppLaunchContext>,
) -> Result<(), glib::Error> {
    // GIO receives one absolute local file as data, even for a basename like "--help".
    app.launch(&[File::for_path(path)], context)
}

#[cfg(test)]
mod tests;
