use std::borrow::Cow;
use std::fmt;

use bifrostlink::AddressT;
use bifrostlink::error::{ErrorT, ListenerForYourRequestHasBeenDeadError, ResponseError};
use serde::{Deserialize, Serialize};

pub mod editor;
mod errors;
mod fs;
pub mod gateway;
pub mod iroh_tunnel;
pub mod port;
pub mod session_cookie;
pub mod stream_ledger;

pub mod pds {
	pub use bifrostlink::pds::*;
}
pub mod pds_native;

#[allow(
	dead_code,
	non_camel_case_types,
	non_snake_case,
	unused_imports,
	unused_parens,
	unused_variables,
	clippy::all
)]
pub mod generated;

pub use generated::remowt::{IrohAddr, TunnelAddr};

#[derive(Clone, Serialize, Hash, Eq, Debug, PartialEq, Deserialize)]
pub enum Address {
	User,
	Agent,
	AgentPrivileged,
	Plugin(u16),
	Ephemeral(uuid::Uuid),
}
impl AddressT for Address {
	fn encode(&self, output: &mut pds::Output) -> pds::Result<()> {
		match self {
			Address::User => output.write(&[0]),
			Address::Agent => output.write(&[1]),
			Address::AgentPrivileged => output.write(&[2]),
			Address::Plugin(id) => {
				output.write(&[3]);
				output.write(&id.to_be_bytes());
			}
			Address::Ephemeral(id) => {
				output.write(&[4]);
				output.write(id.as_bytes());
			}
		}
		Ok(())
	}
	fn decode(input: &mut pds::Input<'_>) -> pds::Result<Self> {
		Ok(match input.read()? {
			0 => Address::User,
			1 => Address::Agent,
			2 => Address::AgentPrivileged,
			3 => Address::Plugin(u16::from_be_bytes(input.exact()?)),
			4 => Address::Ephemeral(uuid::Uuid::from_bytes(input.exact()?)),
			_ => return Err(pds::Error::InvalidValue),
		})
	}
}

pub mod plugin;

#[derive(thiserror::Error, Debug)]
pub enum Error {
	#[error("listener is dead")]
	ListenerDead,
	#[error("response: {0}")]
	Response(String),
}

impl From<ListenerForYourRequestHasBeenDeadError> for Error {
	fn from(_value: ListenerForYourRequestHasBeenDeadError) -> Self {
		Self::ListenerDead
	}
}
impl From<serde_json::Error> for Error {
	fn from(e: serde_json::Error) -> Self {
		Self::Response(format!("{e}"))
	}
}
impl From<pds::Error> for Error {
	fn from(e: pds::Error) -> Self {
		Self::Response(format!("{e}"))
	}
}
impl From<Error> for ResponseError {
	fn from(val: Error) -> Self {
		ResponseError(val.to_string())
	}
}
impl From<ResponseError> for Error {
	fn from(value: ResponseError) -> Self {
		Self::Response(value.0)
	}
}
impl ErrorT for Error {}

#[derive(Clone, Debug, PartialEq)]
pub struct Source(pub Cow<'static, str>);
impl fmt::Display for Source {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "<u>{}</u>", self.0)
	}
}

pub struct BifConfig;
impl bifrostlink::Config for BifConfig {
	type Address = Address;

	type Error = Error;
}
