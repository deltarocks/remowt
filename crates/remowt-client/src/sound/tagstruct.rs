//! The values of PulseAudio's native protocol.
//! <https://gitlab.freedesktop.org/pulseaudio/pulseaudio/-/blob/master/src/pulsecore/tagstruct.c>

pub(super) type Properties = Vec<(Vec<u8>, Vec<u8>)>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Value {
	String(Option<Vec<u8>>),
	U32(u32),
	Arbitrary(Vec<u8>),
	Properties(Properties),
	Other(u8, Vec<u8>),
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
	fn take(&mut self, len: usize) -> Option<&'a [u8]> {
		let (taken, rest) = self.0.split_at_checked(len)?;
		self.0 = rest;
		Some(taken)
	}

	fn byte(&mut self) -> Option<u8> {
		self.take(1).map(|b| b[0])
	}

	fn u32(&mut self) -> Option<u32> {
		let bytes = self.take(4)?;
		Some(u32::from_be_bytes(bytes.try_into().ok()?))
	}

	fn string(&mut self) -> Option<Vec<u8>> {
		let end = self.0.iter().position(|b| *b == 0)?;
		let string = self.take(end)?.to_vec();
		self.byte()?;
		Some(string)
	}

	fn arbitrary(&mut self) -> Option<Vec<u8>> {
		let len = usize::try_from(self.u32()?).ok()?;
		Some(self.take(len)?.to_vec())
	}

	fn properties(&mut self) -> Option<Properties> {
		let mut properties = Vec::new();
		loop {
			match self.byte()? {
				b'N' => return Some(properties),
				b't' => {
					let key = self.string()?;
					let (b'L', len, b'x') = (self.byte()?, self.u32()?, self.byte()?) else {
						return None;
					};
					let value = self.arbitrary()?;
					if value.len() != len as usize {
						return None;
					}
					properties.push((key, value));
				}
				_ => return None,
			}
		}
	}

	fn value(&mut self) -> Option<Value> {
		let tag = self.byte()?;
		let whole = self.0;
		let len = match tag {
			b't' => return Some(Value::String(Some(self.string()?))),
			b'N' => return Some(Value::String(None)),
			b'L' => return Some(Value::U32(self.u32()?)),
			b'x' => return Some(Value::Arbitrary(self.arbitrary()?)),
			b'P' => return Some(Value::Properties(self.properties()?)),
			b'1' | b'0' => 0,
			b'B' => 1,
			b'V' => 4,
			b'a' => 6,
			b'R' | b'r' | b'U' | b'T' => 8,
			b'm' => 1 + usize::from(*self.0.first()?),
			b'v' => 1 + usize::from(*self.0.first()?) * 4,
			b'f' => {
				let (b'B', _, b'P') = (self.byte()?, self.byte()?, self.byte()?) else {
					return None;
				};
				self.properties()?;
				let len = whole.len() - self.0.len();
				return Some(Value::Other(tag, whole[..len].to_vec()));
			}
			_ => return None,
		};
		Some(Value::Other(tag, self.take(len)?.to_vec()))
	}
}

pub(super) fn parse(message: &[u8]) -> Option<Vec<Value>> {
	let mut reader = Reader(message);
	let mut values = Vec::new();
	while !reader.0.is_empty() {
		values.push(reader.value()?);
	}
	Some(values)
}

pub(super) fn encode(values: &[Value]) -> Vec<u8> {
	let mut out = Vec::new();
	for value in values {
		match value {
			Value::String(Some(string)) => {
				out.push(b't');
				out.extend(string);
				out.push(0);
			}
			Value::String(None) => out.push(b'N'),
			Value::U32(value) => {
				out.push(b'L');
				out.extend(value.to_be_bytes());
			}
			Value::Arbitrary(data) => arbitrary(&mut out, data),
			Value::Properties(properties) => {
				out.push(b'P');
				for (key, value) in properties {
					out.push(b't');
					out.extend(key);
					out.push(0);
					out.push(b'L');
					out.extend((value.len() as u32).to_be_bytes());
					arbitrary(&mut out, value);
				}
				out.push(b'N');
			}
			Value::Other(tag, data) => {
				out.push(*tag);
				out.extend(data);
			}
		}
	}
	out
}

fn arbitrary(out: &mut Vec<u8>, data: &[u8]) {
	out.push(b'x');
	out.extend((data.len() as u32).to_be_bytes());
	out.extend(data);
}

#[cfg(test)]
mod tests {
	use super::{Value, encode, parse};

	#[test]
	fn values_survive_reencoding() {
		let mut format = b"B\x01P".to_vec();
		format.extend(b"tformat.rate\0L\0\0\0\x03x\0\0\0\x0312\0N");
		let values = vec![
			Value::U32(9),
			Value::String(None),
			Value::String(Some(b"name".to_vec())),
			Value::Other(b'1', vec![]),
			Value::Other(b'a', vec![3, 2, 0, 0, 0xac, 0x44]),
			Value::Other(b'm', vec![2, 1, 2]),
			Value::Other(b'v', vec![1, 0, 1, 0, 0]),
			Value::Other(b'f', format),
			Value::Properties(vec![(b"a".to_vec(), b"b\0".to_vec())]),
			Value::Arbitrary(vec![0; 5]),
		];
		assert_eq!(parse(&encode(&values)), Some(values));
	}

	#[test]
	fn broken_values_are_refused() {
		for broken in [
			&b"L\0\0"[..],
			b"tno end",
			b"?",
			b"x\xff\xff\xff\xff",
			b"Ptkey\0L\0\0\0\x05x\0\0\0\x01aN",
			b"v\x05\0",
		] {
			assert_eq!(parse(broken), None, "{broken:?}");
		}
	}
}
