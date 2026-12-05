pub mod commands;
#[cfg(target_os = "linux")]
pub mod containers;
#[cfg(windows)]
#[path = "containers/windows.rs"]
pub mod containers;
#[cfg(target_os = "linux")]
mod editor;
#[cfg(windows)]
#[path = "editor/windows.rs"]
mod editor;
pub mod git_status;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
#[path = "linux/windows.rs"]
mod linux;
#[cfg(target_os = "linux")]
mod listeners;
#[cfg(windows)]
#[path = "listeners/windows.rs"]
mod listeners;
#[cfg(target_os = "linux")]
mod metrics;
#[cfg(windows)]
#[path = "metrics/windows.rs"]
mod metrics;
pub mod repositories;
#[cfg(target_os = "linux")]
pub mod services;
#[cfg(windows)]
#[path = "services/windows.rs"]
pub mod services;
pub mod webview;
#[cfg(windows)]
mod windows_dialogs;
