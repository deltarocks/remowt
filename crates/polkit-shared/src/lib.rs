use std::collections::HashMap;
use std::{fmt, fs};

use nix::unistd::{Uid, User};
use serde::{Deserialize, Serialize};
use zbus::zvariant::{OwnedValue, Type, Value};

pub struct PidDisplay(pub u32);
impl fmt::Display for PidDisplay {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		if self.0 == 1 {
			f.write_str("<init>")
		} else if let Ok(proc) = fs::read_to_string(format!("/proc/{}/cmdline", self.0)) {
			write!(f, "command: {}", proc.replace("\0", " ").trim_end())
		} else if let Ok(proc) = fs::read_to_string(format!("/proc/{}/comm", self.0)) {
			write!(f, "process: {}", proc.trim_end())
		} else {
			f.write_str("<unknown process>")
		}
	}
}

#[derive(Serialize, Deserialize, Type, PartialEq, Debug)]
pub struct Identity {
	pub kind: String,
	pub details: HashMap<String, OwnedValue>,
}

impl Identity {
	pub fn uid(&self) -> Option<Uid> {
		if self.kind != "unix-user" {
			return None;
		}
		let uid = self.details.get("uid")?;
		let Value::U32(uid) = &**uid else {
			return None;
		};
		Some(Uid::from_raw(*uid))
	}
}

impl fmt::Display for Identity {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self.kind.as_str() {
			"unix-user" => match self.details.get("uid").map(|v| &**v) {
				Some(Value::U32(uid)) => match User::from_uid(Uid::from_raw(*uid)) {
					Ok(Some(u)) => write!(
						f,
						"user: {} {} {}",
						u.name,
						u.uid,
						if u.gecos.is_empty() {
							"".to_owned()
						} else {
							format!(": {}", u.gecos.to_string_lossy())
						}
					),
					Ok(None) => f.write_str("<not found>"),
					Err(e) => write!(f, "<could not get user: {e}>"),
				},

				_ => f.write_str("<unknown uid>"),
			},
			_ => write!(f, "<identity of unknown kind: {}>", self.kind),
		}
	}
}

impl Clone for Identity {
	fn clone(&self) -> Self {
		Self {
			kind: self.kind.clone(),
			details: self
				.details
				.iter()
				.map(|(k, v)| (k.clone(), v.try_clone().expect("no fds are expected")))
				.collect(),
		}
	}
}
