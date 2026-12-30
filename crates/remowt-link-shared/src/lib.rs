use std::borrow::Cow;
use std::fmt;

use bifrostlink::AddressT;
use serde::{Deserialize, Serialize};

#[cfg(unix)]
pub mod clipboard;
pub mod editor;
mod errors;
mod fs;
#[cfg(unix)]
pub mod gateway;
pub mod iroh_tunnel;
pub mod link;
pub mod pipe;
pub mod port;
pub mod prompt;
pub mod session;
#[cfg(unix)]
pub mod socket;
pub mod stream_ledger;
pub mod window;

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
pub mod generated {
	include!(concat!(env!("OUT_DIR"), "/remowt/mod.rs"));
}

#[derive(Clone, Copy, Serialize, Hash, Eq, Debug, PartialEq, Deserialize)]
pub struct ConnId(pub uuid::Uuid);
impl ConnId {
	pub fn generate() -> Self {
		Self(uuid::Uuid::new_v4())
	}
}
impl fmt::Display for ConnId {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "{}", self.0.simple())
	}
}
impl std::str::FromStr for ConnId {
	type Err = uuid::Error;
	fn from_str(s: &str) -> Result<Self, Self::Err> {
		Ok(Self(s.parse()?))
	}
}

#[derive(Clone, Serialize, Hash, Eq, Debug, PartialEq, Deserialize)]
pub enum Address {
	User,
	Agent(ConnId),
	AgentPrivileged(ConnId),
	Plugin(ConnId, u16),
	Ephemeral(Option<ConnId>, uuid::Uuid),
}
impl Address {
	pub fn conn(&self) -> Option<ConnId> {
		match self {
			Address::Agent(conn) | Address::AgentPrivileged(conn) | Address::Plugin(conn, _) => {
				Some(*conn)
			}
			Address::Ephemeral(conn, _) => *conn,
			Address::User => None,
		}
	}
}
impl Address {
	pub(crate) fn write<S>(&self, output: &mut pds::Output<S>) {
		match self {
			Address::User => output.write(&[0]),
			Address::Agent(conn) => {
				output.write(&[1]);
				output.write(conn.0.as_bytes());
			}
			Address::AgentPrivileged(conn) => {
				output.write(&[2]);
				output.write(conn.0.as_bytes());
			}
			Address::Plugin(conn, id) => {
				output.write(&[3]);
				output.write(conn.0.as_bytes());
				output.write(&id.to_be_bytes());
			}
			Address::Ephemeral(None, id) => {
				output.write(&[4]);
				output.write(id.as_bytes());
			}
			Address::Ephemeral(Some(conn), id) => {
				output.write(&[5]);
				output.write(conn.0.as_bytes());
				output.write(id.as_bytes());
			}
		}
	}

	pub(crate) fn size(&self) -> usize {
		match self {
			Address::User => 1,
			Address::Agent(_) | Address::AgentPrivileged(_) | Address::Ephemeral(None, _) => 17,
			Address::Plugin(..) => 19,
			Address::Ephemeral(Some(_), _) => 33,
		}
	}

	pub(crate) fn read<'i, B: pds::Backing<'i>>(
		input: &mut pds::Input<'i, B>,
	) -> pds::Result<Self> {
		fn conn<'i, B: pds::Backing<'i>>(input: &mut pds::Input<'i, B>) -> pds::Result<ConnId> {
			Ok(ConnId(uuid::Uuid::from_bytes(input.exact()?)))
		}
		Ok(match input.read()? {
			0 => Address::User,
			1 => Address::Agent(conn(input)?),
			2 => Address::AgentPrivileged(conn(input)?),
			3 => {
				let conn = conn(input)?;
				Address::Plugin(conn, u16::from_be_bytes(input.exact()?))
			}
			4 => Address::Ephemeral(None, uuid::Uuid::from_bytes(input.exact()?)),
			5 => {
				let conn = conn(input)?;
				Address::Ephemeral(Some(conn), uuid::Uuid::from_bytes(input.exact()?))
			}
			_ => return Err(pds::Error::from(pds::NoArmMatched {})),
		})
	}
}

impl AddressT for Address {
	fn encode(&self, output: &mut pds::Output) -> pds::Result<()> {
		self.write(output);
		Ok(())
	}
	fn decode(input: &mut pds::Input<'_>) -> pds::Result<Self> {
		Address::read(input)
	}
}

#[cfg(test)]
pub(crate) const TEST_CONN: ConnId = ConnId(uuid::Uuid::nil());
#[cfg(test)]
pub(crate) const TEST_AGENT: Address = Address::Agent(TEST_CONN);

pub mod plugin;

pub use generated::remowt::Error;

#[derive(Clone, Debug, PartialEq)]
pub struct Source(pub Cow<'static, str>);
impl fmt::Display for Source {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		self.0.fmt(f)
	}
}

pub struct BifConfig;
impl bifrostlink::Config for BifConfig {
	type Address = Address;

	fn import_route(me: &Address, neighbor: &Address, to: &Address, _path: &[Address]) -> bool {
		match (me, neighbor) {
			(_, Address::User) => true,
			(Address::User, Address::Agent(conn) | Address::AgentPrivileged(conn)) => {
				matches!(to, Address::Plugin(..) | Address::Ephemeral(..))
					&& to.conn() == Some(*conn)
			}
			(_, Address::Agent(_) | Address::AgentPrivileged(_)) => true,
			(_, Address::Plugin(..) | Address::Ephemeral(..)) => false,
		}
	}

	fn forward(
		me: &Address,
		_arrived_from: &Address,
		sender: &Address,
		receiver: &Address,
		_transit: bifrostlink::Transit,
	) -> bool {
		*me != Address::User || sender.conn() == receiver.conn()
	}
}

#[cfg(test)]
mod tests {
	use bifrostlink::AddressT as _;

	use super::{Address, ConnId, pds};

	#[test]
	fn addresses_round_trip_and_keep_connections_apart() {
		let one = ConnId::generate();
		let other = ConnId::generate();
		let all = [
			Address::User,
			Address::Agent(one),
			Address::Agent(other),
			Address::AgentPrivileged(one),
			Address::Plugin(one, 7),
			Address::Plugin(other, 7),
			Address::Ephemeral(None, uuid::Uuid::new_v4()),
			Address::Ephemeral(Some(one), uuid::Uuid::new_v4()),
		];
		let mut seen = std::collections::HashSet::new();
		for address in &all {
			let mut output = pds::Output::new();
			address.encode(&mut output).expect("encoded");
			let bytes = output.into_inner();
			let mut input = pds::Input::new(&bytes);
			assert_eq!(&Address::decode(&mut input).expect("decoded"), address);
			assert_eq!(input.remaining(), 0);
			assert!(seen.insert(bytes));
		}
		assert_eq!(one.to_string().parse::<ConnId>().expect("parsed"), one);
	}

	#[test]
	fn the_user_keeps_connections_apart() {
		use bifrostlink::{Config as _, Transit};

		use super::BifConfig;

		let one = ConnId::generate();
		let other = ConnId::generate();
		let request = Transit::Request {
			service: bifrostlink::INTERNAL_SERVICE_ID,
			method: 0,
		};
		let forward = |me: &Address, sender: &Address, receiver: &Address| {
			BifConfig::forward(me, sender, sender, receiver, request)
				&& BifConfig::forward(me, receiver, receiver, sender, Transit::Response)
		};
		assert!(forward(
			&Address::User,
			&Address::Agent(one),
			&Address::AgentPrivileged(one)
		));
		assert!(!forward(
			&Address::User,
			&Address::Agent(one),
			&Address::Agent(other)
		));
		assert!(!forward(
			&Address::User,
			&Address::Plugin(one, 2),
			&Address::Plugin(other, 2)
		));
		assert!(forward(
			&Address::Agent(one),
			&Address::Plugin(one, 2),
			&Address::User
		));

		let import = |me: &Address, neighbor: &Address, to: &Address| {
			BifConfig::import_route(me, neighbor, to, &[])
		};
		let user = Address::User;
		let agent = Address::Agent(one);
		assert!(import(&user, &agent, &Address::Plugin(one, 2)));
		assert!(import(
			&user,
			&agent,
			&Address::Ephemeral(Some(one), uuid::Uuid::new_v4())
		));
		assert!(!import(&user, &agent, &Address::Plugin(other, 2)));
		assert!(!import(&user, &agent, &Address::Agent(other)));
		assert!(!import(&user, &agent, &Address::AgentPrivileged(one)));
		assert!(!import(
			&user,
			&agent,
			&Address::Ephemeral(None, uuid::Uuid::new_v4())
		));
		assert!(import(&agent, &user, &Address::Agent(other)));
		assert!(import(&Address::Plugin(one, 2), &agent, &user));
		assert!(!import(&agent, &Address::Plugin(one, 2), &user));
	}
}
