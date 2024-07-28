use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::future::pending;
use std::sync::LazyLock;

use anyhow::Context as _;
use clap::Parser;
use nix::unistd::{setuid, Uid, User};
use pam_client::{Context, ConversationHandler, ErrorCode};
use tokio::task::spawn_blocking;
use zbus::blocking;
use zbus::message::Header;
use zbus::zvariant::OwnedValue;
use zbus::{
    blocking::Connection as BlockingConnection,
    fdo::{Error as FdoError, Result as FdoResult},
    interface, proxy, Connection,
};

struct Helper {
    connection: Connection,
    blocking_connection: BlockingConnection,
}

static ALLOWED_ENVIRONMENT: LazyLock<HashSet<&str>> = LazyLock::new(|| {
    [
        // pam ssh agent auth
        "SSH_AUTH_SOCK",
        // ssh itself provides this when running PAM
        "SSH_AUTH_INFO_0",
        // contains user which ran sudo
        "SUDO_USER",
    ]
    .into_iter()
    .collect()
});

struct Conversation {
    responder: PolkitResponderProxyBlocking<'static>,
}
impl Conversation {
    fn prompt_inner(&self, echo: bool, prompt: &CStr) -> Result<CString, ErrorCode> {
        let out = self
            .responder
            .prompt(echo, &prompt.to_string_lossy())
            .map_err(|_| ErrorCode::CONV_ERR)?;
        Ok(CString::new(out).map_err(|_| ErrorCode::CONV_AGAIN)?)
    }
    fn text_inner(&self, error: bool, msg: &CStr) {
        let msg = msg.to_string_lossy();
        let _ = self.responder.text(error, &msg);
    }
}
impl ConversationHandler for Conversation {
    fn prompt_echo_on(&mut self, prompt: &CStr) -> Result<CString, ErrorCode> {
        self.prompt_inner(true, prompt)
    }

    fn prompt_echo_off(&mut self, prompt: &CStr) -> Result<CString, ErrorCode> {
        self.prompt_inner(false, prompt)
    }

    fn text_info(&mut self, msg: &CStr) {
        self.text_inner(false, msg)
    }

    fn error_msg(&mut self, msg: &CStr) {
        self.text_inner(true, msg)
    }

    fn radio_prompt(&mut self, prompt: &CStr) -> Result<bool, ErrorCode> {
        let prompt = prompt.to_string_lossy();
        let result = self
            .responder
            .radio(&prompt)
            .map_err(|_| ErrorCode::CONV_ERR)?;
        Ok(result)
    }
}

#[proxy(
    default_service = "org.freedesktop.DBus",
    default_path = "/org/freedesktop/DBus"
)]
trait DBus {
    fn get_connection_credentials(&self, body: &str) -> zbus::Result<HashMap<String, OwnedValue>>;
}

#[proxy(default_path = "/lach/PolkitResponder")]
trait PolkitResponder {
    fn prompt(&self, echo: bool, prompt: &str) -> zbus::Result<String>;
    fn text(&self, error: bool, msg: &str) -> zbus::Result<()>;
    fn radio(&self, msg: &str) -> zbus::Result<bool>;
}

#[interface(name = "lach.PolkitHelper")]
impl Helper {
    async fn init_conversation(
        &self,
        environment: HashMap<String, String>,
        #[zbus(header)] hdr: Header<'_>,
    ) -> zbus::fdo::Result<()> {
        let Some(sender) = hdr.sender().map(|v| v.to_owned()) else {
            return Err(zbus::fdo::Error::AuthFailed("missing sender".to_owned()));
        };

        let dbus = DBusProxy::new(&self.connection).await?;

        let reply = dbus
            .get_connection_credentials("org.freedesktop.DBus")
            .await?;
        let uid: u32 = (&reply["UnixUserID"]).try_into().unwrap();

        let blocking_connection = self.blocking_connection.clone();
        let thread_result: FdoResult<()> = spawn_blocking(move || {
            let user = User::from_uid(Uid::from_raw(uid))
                .map_err(|_| zbus::fdo::Error::AuthFailed("error querying user".to_owned()))?
                .ok_or_else(|| zbus::fdo::Error::AuthFailed("uid not found".to_owned()))?;

            let responder = PolkitResponderProxyBlocking::new(&blocking_connection, sender)?;
            let conversation = Conversation { responder };
            let mut ctx = Context::new(
                // TODO: Should another scope be used?
                "login",
                Some(&user.name),
                conversation,
            )
            .map_err(|_| FdoError::Failed("pam context init failed".to_owned()))?;

            for (k, v) in environment {
                if k.contains('=') || !ALLOWED_ENVIRONMENT.contains(k.as_str()) {
                    continue;
                }
                let _ = ctx.putenv(format!("{k}={v}"));
            }

            Ok(())
        })
        .await
        .map_err(|_| FdoError::Failed("thread spawn failed".to_owned()))?;

        thread_result?;
        // Context::new(hdr.)
        //
        Ok(())
    }
}

const OBJ_PATH: &str = "/lach/polkitHelper";

#[derive(Parser)]
struct Opts {
    /// Not recommended: start as a session connection, then use escalation
    /// to respond to polkit requests.
    #[arg(long)]
    session: bool,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let opts = Opts::parse();
    let connection = if opts.session {
        Connection::session().await
    } else {
        Connection::system().await
    }
    .context("failed to open connection")?;

    let session = opts.session;
    let blocking_connection: anyhow::Result<BlockingConnection> = spawn_blocking(move || {
        Ok(if session {
            BlockingConnection::session()?
        } else {
            BlockingConnection::system()?
        })
    })
    .await?;
    let blocking_connection = blocking_connection.context("failed to open blocking connection")?;

    if opts.session {
        setuid(Uid::from_raw(0))
            .context("polkit-helper needs to be suid if run in session mode")?;
    }

    connection
        .object_server()
        .at(
            OBJ_PATH,
            Helper {
                connection: connection.clone(),
                blocking_connection,
            },
        )
        .await
        .context("failed listen path")?;

    connection
        .request_name("lach.PolkitHelper")
        .await
        .context("failed to request name")?;

    pending().await
}
