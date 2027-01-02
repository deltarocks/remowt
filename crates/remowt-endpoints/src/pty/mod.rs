pub use remowt_link_shared::generated::remowt::pty::service::Client as PtyClient;
pub use remowt_link_shared::generated::remowt::pty::service::Error;
pub use remowt_link_shared::generated::remowt::pty::{Foreground, Shell, ShellSpec};

#[cfg(any(windows, test))]
mod command_line;
#[cfg(target_os = "linux")]
mod guard;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(any(target_os = "linux", windows))]
mod server;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
pub use guard::guard;
#[cfg(target_os = "linux")]
pub use linux::{AsyncPty, Process, Resizer, Shell as OwnShell, spawn};
#[cfg(any(target_os = "linux", windows))]
pub use server::Pty;

pub const GUARD: &str = "pty-guard";
