use futures::Future;
use polkit_shared::Identity;
use ui_prompt::Prompter;

mod suid;
mod dbus;

pub use suid::SuidHelper;
pub use dbus::DbusHelper;

pub trait Helper {
    fn help_me<P: Prompter + Send + Sync + 'static>(
        &self,
        cookie: &str,
        prompt: P,
        identity: Identity,
    ) -> impl Future<Output = anyhow::Result<()>> + Send;
}
