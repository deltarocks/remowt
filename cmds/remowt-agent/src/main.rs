use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::io::{stdout, Write};
use std::marker::PhantomData;
use std::sync::{Arc, Mutex, OnceLock};
use std::{future, process};

use clap::Parser;
use polkit_shared::{emphasize, BackendRequest, Identity, PidDisplay};
use tokio::runtime::Handle;
use tokio::task::{AbortHandle, JoinHandle, LocalSet};
use tracing::{info, trace};
use ui_prompt::dbus::DbusPrompterInterface;
use ui_prompt::rofi::RofiPrompter;
use ui_prompt::{PrependSourcePrompter, Prompter, Source};
use zbus::zvariant::{OwnedValue, Str};
use zbus::{fdo, ObjectServer};
use zbus::{interface, proxy, Connection};
use zbus_polkit::policykit1::Subject;

struct TemporaryPrompterInterface<P: Prompter + Send + Sync + 'static> {
    connection: Connection,
    path: String,
    _marker: PhantomData<P>,
}
impl<P: Prompter + Send + Sync + 'static> TemporaryPrompterInterface<P> {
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

struct CancelTaskOnDrop {
    tasks: Arc<Mutex<HashMap<String, AbortHandle>>>,
    handle: String,
}
impl Drop for CancelTaskOnDrop {
    fn drop(&mut self) {
        info!("cancel on drop");
        if let Some(task) = self
            .tasks
            .lock()
            .expect("not poisoned")
            .remove(&self.handle)
        {
            task.abort();
        }
    }
}

struct Agent {
    helper: PolkitHelperProxy<'static>,
    tasks: Arc<Mutex<HashMap<String, AbortHandle>>>,
    connection: Connection,
}
impl Agent {
    async fn new(connection: Connection) -> anyhow::Result<Self> {
        Ok(Self {
            helper: PolkitHelperProxy::new(&connection).await?,
            tasks: Arc::new(Mutex::new(HashMap::new())),
            connection,
        })
    }
}

#[interface(name = "org.freedesktop.PolicyKit1.AuthenticationAgent")]
impl Agent {
    /// BeginAuthentication method
    #[allow(clippy::too_many_arguments)]
    async fn begin_authentication(
        &self,
        action_id: String,
        message: String,
        icon_name: String,
        mut details: BTreeMap<String, String>,
        cookie: String,
        identities: Vec<Identity>,
    ) -> zbus::fdo::Result<()> {
        use std::fmt::Write;
        info!("begin auth");
        let _cancel_guard = Arc::new(OnceLock::new());
        let task = {
            let connection = self.connection.clone();
            let helper = self.helper.clone();
            let cookie = cookie.clone();
            let _cancel_guard = _cancel_guard.clone();
            tokio::task::spawn(async move {
                let _cancel_guard = _cancel_guard.clone();
                trace!("conversation task");
                let mut description = format!("{message}\n\n<b>Action id:</b> {action_id}",);
                if let Some(subject) = details.remove("polkit.caller-pid") {
                    let _ = write!(description, "\n<b>Caller:</b> ");
                    if let Ok(pid) = subject.parse::<u32>() {
                        let _ = write!(description, "{}", PidDisplay(pid));
                    } else {
                        let _ = write!(description, "{}", emphasize("invalid pid"));
                    }
                }
                if let Some(subject) = details.remove("polkit.subject-pid") {
                    let _ = write!(description, "\n<b>Subject:</b> ");
                    if let Ok(pid) = subject.parse::<u32>() {
                        let _ = write!(description, "{}", PidDisplay(pid));
                    } else {
                        let _ = write!(description, "{}", emphasize("invalid pid"));
                    }
                }
                let mut prompter = PrependSourcePrompter {
                    source: vec![Source(Cow::Borrowed("polkit agent"))],
                    description: description.clone(),
                    prompter: RofiPrompter,
                };

                let identity_displays: Vec<String> =
                    identities.iter().map(|v| v.to_string()).collect();
                let identity_displays: Vec<&str> =
                    identity_displays.iter().map(|v| v.as_str()).collect();
                info!("choose identity");
                let choosen_identity = match identity_displays.len() {
                    0 => {
                        return Err(fdo::Error::AuthFailed(
                            "no identity to authenticate as".to_owned(),
                        ))
                    }
                    1 => 0,
                    _ => {
                        prompter
                            .prompt_enum(
                                "Identity",
                                "Select identity to use for polkit authorization",
                                &identity_displays,
                                &[],
                            )
                            .await?
                    }
                };
                info!("identity chosen");

                let _ = write!(
                    description,
                    "\n<b>Identity:</b> {}",
                    identities[choosen_identity as usize]
                );
                prompter.description = description;

                prompter.source.push(Source(Cow::Borrowed("polkit daemon")));
                // let connection = Connection::system().await?;
                // let helper = PolkitHelperProxy::new(&connection).await?;
                let prompter = TemporaryPrompterInterface::new(connection, prompter).await;
                info!("init conv");
                helper
                    .init_conversation(
                        BackendRequest {
                            cookie: cookie.to_owned(),
                            environment: HashMap::new(),
                            prompter_path: prompter.path.clone(),
                            // TODO: Let user choose
                            identity: identities[choosen_identity as usize].clone(),
                        }, // cookie.to_owned(), HashMap::new(), prompter.path.clone()
                    )
                    .await?;
                println!("ASKED");
                dbg!(action_id, message, icon_name, details, cookie, identities);

                Ok(())
            })
        };
        self.tasks
            .lock()
            .unwrap()
            .insert(cookie.clone(), task.abort_handle());
        info!("abort handle stored");
        let _ = _cancel_guard.set(CancelTaskOnDrop {
            tasks: self.tasks.clone(),
            handle: cookie.clone(),
        });

        let _ = task.await;

        Ok(())
    }

    /// CancelAuthentication method
    async fn cancel_authentication(&self, cookie: &str) -> zbus::fdo::Result<()> {
        info!("auth cancelled");
        if let Some(abort) = self.tasks.lock().unwrap().remove(cookie) {
            info!("abort handle found");
            abort.abort();
        }
        // debug!("Authentication cancled ! {cookie}");
        Ok(())
    }
}

const OBJ_PATH: &str = "/org/freedesktop/PolicyKit1/AuthenticationAgent";

#[proxy(
    interface = "lach.PolkitHelper",
    default_service = "lach.polkit.helper1",
    default_path = "/lach/PolkitHelper"
)]
trait PolkitHelper {
    fn init_conversation(&self, request: BackendRequest) -> zbus::Result<()>;
}

#[derive(Parser)]
enum Opts {
    Agent,
    AskPass { description: String },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt::init();
    let opts = Opts::parse();

    match opts {
        Opts::Agent => {
            trace!("started");
            let conn = Connection::system().await?;

            let proxy = zbus_polkit::policykit1::AuthorityProxy::new(&conn).await?;
            conn.object_server()
                .at(OBJ_PATH, Agent::new(conn.clone()).await?)
                .await?;

            let session_id = std::env::var("XDG_SESSION_ID")?;
            let mut details = HashMap::new();
            let val: OwnedValue = {
                let wrapped: Str<'_> = session_id.into();
                wrapped.into()
            };
            details.insert("session-id".to_string(), val);
            proxy
                .register_authentication_agent(
                    &Subject {
                        subject_kind: "unix-session".to_string(),
                        subject_details: details,
                    },
                    "C",
                    OBJ_PATH,
                )
                .await?;
        }
        Opts::AskPass { description } => {
            let password = RofiPrompter
                .prompt_text(false, &description, "SSH password request", &[])
                .await?;
            stdout().lock().write_all(password.as_bytes())?;
        }
    }

    future::pending().await
}
