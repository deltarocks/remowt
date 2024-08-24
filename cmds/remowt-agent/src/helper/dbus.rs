use std::collections::HashMap;
use std::marker::PhantomData;

use polkit_shared::{BackendRequest, Identity};
use tokio::runtime::Handle;
use ui_prompt::dbus::DbusPrompterInterface;
use ui_prompt::Prompter;
use zbus::Connection;

use crate::PolkitHelperProxy;

use super::Helper;


struct TemporaryPrompterInterface<P: Prompter + 'static> {
    connection: Connection,
    path: String,
    _marker: PhantomData<P>,
}
impl<P: Prompter + 'static> TemporaryPrompterInterface<P> {
    async fn new(connection: Connection, prompter: P) -> Self {
        let path = format!(
            "/remowt/prompters/{}",
            uuid::Uuid::new_v4().to_string().replace("-", "_")
        );
        let _ = connection
            .object_server()
            .at(path.clone(), DbusPrompterInterface(prompter))
            .await;
        Self {
            connection,
            path,
            _marker: PhantomData,
        }
    }
}
impl<P: Prompter + Send + Sync + 'static> Drop for TemporaryPrompterInterface<P> {
    fn drop(&mut self) {
        // FIXME: block_in_place prevents to moving to current_thread runtime
        // There should be a blocking way to remove ObjectServer listener.
        // As far as I can see, it is only async because of async RwLock, shouldn't it be
        // just a sync lock?
        tokio::task::block_in_place(move || {
            Handle::current().block_on(async {
                let _ = self
                    .connection
                    .object_server()
                    .remove::<DbusPrompterInterface<P>, String>(self.path.clone())
                    .await;
            });
        });
    }
}

pub struct DbusHelper {
    connection: Connection,
    helper: PolkitHelperProxy<'static>,
}
impl Helper for DbusHelper {
    async fn help_me<P: Prompter + Send + Sync + 'static>(
        &self,
        cookie: &str,
        prompter: P,
        identity: Identity,
    ) -> anyhow::Result<()> {
        let prompter = TemporaryPrompterInterface::new(self.connection.clone(), prompter).await;
        self.helper
            .init_conversation(
                BackendRequest {
                    cookie: cookie.to_owned(),
                    environment: HashMap::new(),
                    prompter_path: prompter.path.clone(),
                    identity,
                }, // cookie.to_owned(), HashMap::new(), prompter.path.clone()
            )
            .await?;
        Ok(())
    }
}
