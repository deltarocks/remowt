use std::collections::HashMap;

const MAX_UID: usize = 100;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Key {
	pub(super) uid: String,
	pub(super) fingerprint: String,
}

#[derive(Default)]
pub(super) struct SecretKeys {
	pub(super) primaries: Vec<String>,
	pub(super) by_grip: HashMap<String, Key>,
}

pub(super) fn parse_secret_keys(listing: &str) -> SecretKeys {
	let mut out = SecretKeys::default();
	let mut block: Vec<(String, String)> = Vec::new();
	let mut uid: Option<String> = None;
	let mut primary = false;
	let mut fingerprint = String::new();
	for line in listing.lines() {
		let fields: Vec<&str> = line.split(':').collect();
		let value = fields.get(9).copied().unwrap_or_default();
		match fields[0] {
			"sec" => {
				finish(&mut out, &mut block, uid.take());
				primary = true;
			}
			"ssb" => primary = false,
			"fpr" => {
				value.clone_into(&mut fingerprint);
				if primary {
					out.primaries.push(fingerprint.clone());
				}
			}
			"grp" => block.push((value.to_owned(), fingerprint.clone())),
			"uid" if uid.is_none() => uid = Some(display_uid(value)),
			_ => {}
		}
	}
	finish(&mut out, &mut block, uid);
	out
}

fn finish(out: &mut SecretKeys, block: &mut Vec<(String, String)>, uid: Option<String>) {
	let uid = uid.unwrap_or_else(|| "no user id".to_owned());
	for (grip, fingerprint) in block.drain(..) {
		out.by_grip.insert(
			grip,
			Key {
				uid: uid.clone(),
				fingerprint,
			},
		);
	}
}

fn display_uid(raw: &str) -> String {
	raw.replace("\\x3a", ":")
		.replace("\\x5c", "\\")
		.chars()
		.filter(|c| !c.is_control())
		.take(MAX_UID)
		.collect()
}

#[cfg(test)]
mod tests {
	use super::parse_secret_keys;

	#[test]
	fn subkeys_carry_their_own_fingerprint_and_the_primarys_uid() {
		let keys = parse_secret_keys(
			"sec:u:255:22:D0:1:::u:::scESC:::+::ed25519:::0:\n\
			fpr:::::::::AAAA:\n\
			grp:::::::::G1:\n\
			uid:u::::1::B::First \\x3a <a@b>::::::::::0:\n\
			uid:u::::1::B::Second::::::::::0:\n\
			ssb:u:255:18:76:1::::::e:::+::cv25519::\n\
			fpr:::::::::BBBB:\n\
			grp:::::::::G2:\n\
			sec:u:255:22:D1:1:::u:::scESC:::+::ed25519:::0:\n\
			fpr:::::::::CCCC:\n\
			grp:::::::::G3:\n\
			uid:u::::1::B::Other::::::::::0:\n",
		);
		assert_eq!(keys.primaries, ["AAAA", "CCCC"]);
		assert_eq!(keys.by_grip["G2"].uid, "First : <a@b>");
		assert_eq!(keys.by_grip["G2"].fingerprint, "BBBB");
		assert_eq!(keys.by_grip["G3"].uid, "Other");
	}
}
