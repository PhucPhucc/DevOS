use std::{
    collections::BTreeMap,
    env,
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::{Path, PathBuf},
    sync::Mutex,
    time::Duration,
};

use serde::Deserialize;
use serde_json::Value;
use tauri::ipc::Channel;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    time::{sleep, timeout},
};

const FRAME_LIMIT: usize = 256 * 1024;
const WINDOW_LIMIT: usize = 32;
const CONNECT_DEADLINE: Duration = Duration::from_secs(1);
const RECONNECT_DELAY: Duration = Duration::from_secs(5);

#[derive(Default)]
pub(crate) struct NiriVisibility(Mutex<Delivery>);

#[derive(Default)]
struct Delivery {
    started: bool,
    hidden: bool,
    listener: Option<Channel<bool>>,
}

impl NiriVisibility {
    pub(crate) fn subscribe(&self, listener: Channel<bool>) -> bool {
        let mut delivery = self.0.lock().unwrap();
        let _ = listener.send(delivery.hidden);
        delivery.listener = Some(listener);
        !std::mem::replace(&mut delivery.started, true)
    }

    fn publish(&self, hidden: bool) {
        let mut delivery = self.0.lock().unwrap();
        if std::mem::replace(&mut delivery.hidden, hidden) != hidden
            && let Some(listener) = &delivery.listener
            && listener.send(hidden).is_err()
        {
            delivery.listener = None;
        }
    }

    pub(crate) async fn watch(&self, app_id: &str) {
        let Some(path) = socket_path() else {
            return;
        };
        // SAFETY: geteuid returns the effective user ID without dereferencing memory.
        let uid = unsafe { libc::geteuid() };
        loop {
            let _ = self.read_events(&path, uid, app_id).await;
            self.publish(false);
            sleep(RECONNECT_DELAY).await;
        }
    }

    async fn read_events(&self, path: &Path, uid: u32, app_id: &str) -> Option<()> {
        let mut input = timeout(CONNECT_DEADLINE, async {
            let directory = tokio::fs::symlink_metadata(path.parent()?).await.ok()?;
            if !directory.is_dir() || directory.uid() != uid || directory.mode() & 0o077 != 0 {
                return None;
            }
            let metadata = tokio::fs::symlink_metadata(path).await.ok()?;
            if !metadata.file_type().is_socket() || metadata.uid() != uid {
                return None;
            }
            let mut socket = UnixStream::connect(path).await.ok()?;
            if socket.peer_cred().ok()?.uid() != uid {
                return None;
            }
            socket.write_all(b"\"EventStream\"\n").await.ok()?;
            socket.shutdown().await.ok()?;
            let mut input = BufReader::new(socket);
            let reply = read_frame(&mut input).await?;
            (reply.get("Ok").and_then(Value::as_str) == Some("Handled")).then_some(input)
        })
        .await
        .ok()??;
        let mut state = DesktopState::default();
        while let Some(frame) = read_frame(&mut input).await {
            state.apply(frame, std::process::id(), app_id)?;
            if state.windows.len() > WINDOW_LIMIT {
                return None;
            }
            self.publish(state.hidden());
        }
        None
    }
}

fn socket_path() -> Option<PathBuf> {
    let path = PathBuf::from(env::var_os("NIRI_SOCKET")?);
    let runtime = PathBuf::from(env::var_os("XDG_RUNTIME_DIR")?);
    (path.is_absolute()
        && path.parent() == Some(runtime.as_path())
        && path.file_name()?.as_encoded_bytes().starts_with(b"niri."))
    .then_some(path)
}

async fn read_frame(input: &mut BufReader<UnixStream>) -> Option<Value> {
    let mut frame = Vec::new();
    let size = input
        .take((FRAME_LIMIT + 1) as u64)
        .read_until(b'\n', &mut frame)
        .await
        .ok()?;
    if size > FRAME_LIMIT || !frame.ends_with(b"\n") {
        return None;
    }
    serde_json::from_slice(&frame).ok()
}

#[derive(Deserialize)]
struct Workspace {
    id: u64,
    output: Option<String>,
    is_active: bool,
}

#[derive(Deserialize)]
struct Window {
    id: u64,
    pid: Option<u32>,
    app_id: Option<String>,
    workspace_id: Option<u64>,
}

#[derive(Default)]
struct DesktopState {
    workspaces: Vec<Workspace>,
    windows: BTreeMap<u64, Option<u64>>,
    overview_open: bool,
}

impl DesktopState {
    fn apply(&mut self, frame: Value, pid: u32, app_id: &str) -> Option<()> {
        let mut frame = frame.as_object()?.iter();
        let (kind, payload) = frame.next()?;
        if frame.next().is_some() {
            return None;
        }
        match kind.as_str() {
            "WorkspacesChanged" => {
                self.workspaces = Vec::deserialize(payload.get("workspaces")?).ok()?;
            }
            "WorkspaceActivated" => {
                let id = payload.get("id")?.as_u64()?;
                let output = self
                    .workspaces
                    .iter()
                    .find(|item| item.id == id)?
                    .output
                    .clone();
                for workspace in self
                    .workspaces
                    .iter_mut()
                    .filter(|item| item.output == output)
                {
                    workspace.is_active = workspace.id == id;
                }
            }
            "WindowsChanged" => {
                let windows = Vec::<Window>::deserialize(payload.get("windows")?).ok()?;
                self.windows.clear();
                for window in windows {
                    self.update_window(window, pid, app_id);
                }
            }
            "WindowOpenedOrChanged" => {
                self.update_window(
                    Window::deserialize(payload.get("window")?).ok()?,
                    pid,
                    app_id,
                );
            }
            "WindowClosed" => {
                self.windows.remove(&payload.get("id")?.as_u64()?);
            }
            "OverviewOpenedOrClosed" => self.overview_open = payload.get("is_open")?.as_bool()?,
            _ => {}
        }
        Some(())
    }

    fn update_window(&mut self, window: Window, pid: u32, app_id: &str) {
        if window.pid == Some(pid)
            && matches!(window.app_id.as_deref(), Some(id) if id == app_id || id == "devos")
        {
            self.windows.insert(window.id, window.workspace_id);
        } else {
            self.windows.remove(&window.id);
        }
    }

    fn hidden(&self) -> bool {
        if self.overview_open || self.windows.len() != 1 {
            return false;
        }
        let id = self.windows.values().next().copied().flatten();
        self.workspaces.iter().any(|workspace| {
            id == Some(workspace.id)
                && !workspace.is_active
                && workspace.output.as_ref().is_some_and(|output| {
                    self.workspaces
                        .iter()
                        .any(|active| active.is_active && active.output.as_ref() == Some(output))
                })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn pauses_only_on_a_known_inactive_workspace_and_respects_other_outputs() {
        let mut state = DesktopState::default();
        let mut event = |frame| {
            state.apply(frame, 42, "devos").unwrap();
            state.hidden()
        };
        assert!(!event(json!({"WorkspacesChanged": {"workspaces": [
            {"id": 1, "output": "A", "is_active": true},
            {"id": 2, "output": "B", "is_active": true},
            {"id": 3, "output": "B", "is_active": false}
        ]}})));
        assert!(!event(json!({"WindowsChanged": {"windows": [
            {"id": 4, "pid": 42, "app_id": "devos", "workspace_id": 2},
            {"id": 5, "pid": 99, "app_id": "devos", "workspace_id": 1}
        ]}})));
        assert!(event(
            json!({"WorkspaceActivated": {"id": 3, "focused": false}})
        ));
        assert!(event(json!({"NewEvent": {"data": "ignored"}})));
        assert!(!event(json!({"OverviewOpenedOrClosed": {"is_open": true}})));
        assert!(event(json!({"OverviewOpenedOrClosed": {"is_open": false}})));
        assert!(!event(json!({"WindowClosed": {"id": 4}})));
    }
}
