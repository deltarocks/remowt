use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::future;

use pam_client::{Context, ConversationHandler, ErrorCode, Flag};
use serde::Deserialize;
use zbus::zvariant::{OwnedValue, Str, Type, Value};
use zbus::{interface, Connection};
use zbus_polkit::policykit1::Subject;

/// Helper struct that implements serde::Deserialize
#[derive(Deserialize, Type, PartialEq, Debug)]
pub struct Identity<'s> {
    pub kind: &'s str,
    pub details: HashMap<&'s str, Value<'s>>,
}
struct Agent {
    // sessions: HashMap<String, Session>,
}

impl Agent {
    pub fn new() -> Self {
        Self {
            // sessions: HashMap::new(),
        }
    }
}
#[interface(name = "org.freedesktop.PolicyKit1.AuthenticationAgent")]
impl Agent {
    /// BeginAuthentication method
    async fn begin_authentication(
        &mut self,
        action_id: &str,
        message: &str,
        icon_name: &str,
        details: HashMap<&str, &str>,
        cookie: &str,
        identities: Vec<Identity<'_>>,
    ) -> zbus::fdo::Result<()> {
        println!("ASKED");
        dbg!(action_id, message, icon_name, details, cookie, identities);
        // debug!("Authentication asked !");
        // debug!("action_id: {action_id}, message: {message}, icon_name: {icon_name}, details: {details:?}, cookie: {cookie}, identities: {identities:?}");
        //
        // let identities = identities
        //     .into_iter()
        //     .map(TryFrom::try_from)
        //     .collect::<Result<Vec<OwnedIdentity>, <OwnedIdentity as TryFrom<Identity<'_>>>::Error>>(
        //     )
        //     .unwrap();
        // let session = Session {
        //     action_id: action_id.to_string(),
        //     message: message.to_string(),
        //     icon_name: icon_name.to_string(),
        //     cookie: cookie.to_string(),
        //     identities,
        //     selected_identity_index: 0,
        // };
        // let out = authenticate(&session);
        //
        // info!("Responder exit code: {}", out.unwrap());
        //
        // self.sessions.insert(String::from(cookie), session);
        Ok(())
    }

    /// CancelAuthentication method
    async fn cancel_authentication(&self, cookie: &str) -> zbus::fdo::Result<()> {
        println!("CANCELED");
        // debug!("Authentication cancled ! {cookie}");
        Ok(())
    }
}

const OBJ_PATH: &str = "/0lach/polkitAgent";
// #[tokio::main]
async fn mainw() -> anyhow::Result<()> {
    let conn = Connection::system().await?;
    let proxy = zbus_polkit::policykit1::AuthorityProxy::new(&conn).await?;
    conn.object_server().at(OBJ_PATH, Agent::new()).await?;
    // conn.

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

    future::pending::<()>().await;
    Ok(())
}

struct Conv;
impl ConversationHandler for Conv {
    #[doc = " Obtains a string whilst echoing text (e.g. username)"]
    #[doc = ""]
    #[doc = " # Errors"]
    #[doc = " You should return one of the following error codes on failure."]
    #[doc = " - [`ErrorCode::CONV_ERR`]: Conversation failure."]
    #[doc = " - [`ErrorCode::BUF_ERR`]: Memory allocation error."]
    #[doc = " - [`ErrorCode::CONV_AGAIN`]: no result yet, the PAM library should"]
    #[doc = "   pass [`ErrorCode::INCOMPLETE`] to the application and let it"]
    #[doc = "   try again later."]
    fn prompt_echo_on(&mut self, prompt: &CStr) -> Result<CString, ErrorCode> {
        todo!()
    }

    #[doc = " Obtains a string without echoing any text (e.g. password)"]
    #[doc = ""]
    #[doc = " # Errors"]
    #[doc = " You should return one of the following error codes on failure."]
    #[doc = " - [`ErrorCode::CONV_ERR`]: Conversation failure."]
    #[doc = " - [`ErrorCode::BUF_ERR`]: Memory allocation error."]
    #[doc = " - [`ErrorCode::CONV_AGAIN`]: no result yet, the PAM library should"]
    #[doc = "   pass [`ErrorCode::INCOMPLETE`] to the application and let it"]
    #[doc = "   try again later."]
    fn prompt_echo_off(&mut self, prompt: &CStr) -> Result<CString, ErrorCode> {
        dbg!(prompt);
        Ok(CString::new("1").expect("valid"))
    }

    #[doc = " Displays some text."]
    fn text_info(&mut self, msg: &CStr) {
        todo!()
    }

    #[doc = " Displays an error message."]
    fn error_msg(&mut self, msg: &CStr) {
        todo!()
    }
}

#[tokio::main]
async fn main() {
    let mut ctx = Context::new("login", Some("lach"), Conv).expect("context init failed");


    ctx.set_user_prompt(Some("Hello"));
    ctx.authenticate(Flag::NONE).expect("fail?");

    println!("authenticated!");
}
