#![allow(non_snake_case)]

pub use bifrostlink::pds::natives::{
	pds_bool, pds_i32, pds_i64, pds_u8, pds_u16, pds_u32, pds_void,
};
pub use bifrostlink::pds_native::pds_varint;

use bifrostlink::pds::protobuf::{read_varint, varint_size, write_varint};
use bifrostlink::pds::{Error, Input, Output, Result};

fn write_str(output: &mut Output, value: &str) {
	write_varint(output, value.len() as u64);
	output.write(value.as_bytes());
}

fn read_str<'i>(input: &mut Input<'i>) -> Result<&'i str> {
	let len = usize::try_from(read_varint(input)?).map_err(|_| Error::TooLargeInteger)?;
	std::str::from_utf8(input.bytes(len)?).map_err(|_| Error::InvalidValue)
}

fn str_size(value: &str) -> usize {
	varint_size(value.len() as u64) + value.len()
}

pub mod pds_path {
	use super::{Input, Output, Result};

	pub type Ty = camino::Utf8PathBuf;
	pub fn serialize(_0: &Ty, output: &mut Output) -> Result<()> {
		super::write_str(output, _0.as_str());
		Ok(())
	}
	pub fn deserialize(input: &mut Input) -> Result<Ty> {
		Ok(super::read_str(input)?.into())
	}
	pub fn size_of(_0: &Ty) -> usize {
		super::str_size(_0.as_str())
	}
}

pub mod pds_endpoint_id {
	use super::{Error, Input, Output, Result};

	pub type Ty = iroh::EndpointId;
	pub fn serialize(_0: &Ty, output: &mut Output) -> Result<()> {
		output.write(_0.as_bytes());
		Ok(())
	}
	pub fn deserialize(input: &mut Input) -> Result<Ty> {
		Ty::from_bytes(&input.exact()?).map_err(|_| Error::InvalidValue)
	}
	pub fn size_of(_0: &Ty) -> usize {
		_0.as_bytes().len()
	}
}

pub mod pds_address {
	use bifrostlink::AddressT as _;

	use super::{Input, Output, Result};

	pub type Ty = crate::Address;
	pub fn serialize(_0: &Ty, output: &mut Output) -> Result<()> {
		_0.encode(output)
	}
	pub fn deserialize(input: &mut Input) -> Result<Ty> {
		Ty::decode(input)
	}
	pub fn size_of(_0: &Ty) -> usize {
		let mut output = Output::new();
		_0.encode(&mut output).expect("address should be encodable");
		output.into_inner().len()
	}
}

pub mod pds_source {
	use std::borrow::Cow;

	use super::{Input, Output, Result};

	pub type Ty = crate::Source;
	pub fn serialize(_0: &Ty, output: &mut Output) -> Result<()> {
		super::write_str(output, &_0.0);
		Ok(())
	}
	pub fn deserialize(input: &mut Input) -> Result<Ty> {
		Ok(crate::Source(Cow::Owned(
			super::read_str(input)?.to_owned(),
		)))
	}
	pub fn size_of(_0: &Ty) -> usize {
		super::str_size(&_0.0)
	}
}
