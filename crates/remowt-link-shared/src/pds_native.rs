#![allow(non_snake_case)]

pub use bifrostlink::pds::natives::{
	pds_bool, pds_i32be, pds_u8, pds_u16be, pds_u32be, pds_varu64, pds_void,
};

use bifrostlink::pds::protobuf::{read_varint, varint_size, write_varint};
use bifrostlink::pds::{Backing, Error, Input, Output, Result};

fn write_str<S>(output: &mut Output<S>, value: &str) {
	write_varint(output, value.len() as u64);
	output.write(value.as_bytes());
}

fn read_str<'i, B: Backing<'i>>(input: &mut Input<'i, B>) -> Result<String> {
	let len = usize::try_from(read_varint(input)?)
		.map_err(|_| Error::from(bifrostlink::pds::InvalidLength {}))?;
	let bytes = input.u8_slice(len)?;
	std::str::from_utf8(&bytes)
		.map(str::to_owned)
		.map_err(|_| Error::from(bifrostlink::pds::InvalidUtf8 {}))
}

fn str_size(value: &str) -> usize {
	varint_size(value.len() as u64) + value.len()
}

pub mod pds_path {
	use super::{Backing, Input, Output, Result};

	pub type Ty = camino::Utf8PathBuf;
	pub fn serialize<S>(_0: &Ty, output: &mut Output<S>) -> Result<()> {
		super::write_str(output, _0.as_str());
		Ok(())
	}
	pub fn deserialize<'i, B: Backing<'i>>(input: &mut Input<'i, B>) -> Result<Ty> {
		Ok(super::read_str(input)?.into())
	}
	pub fn size_of(_0: &Ty) -> usize {
		super::str_size(_0.as_str())
	}
}

pub mod pds_endpoint_id {
	use super::{Backing, Input, Output, Result};
	use crate::generated::{BytesResult, InvalidEndpointId};

	pub type Ty = iroh::EndpointId;
	pub fn serialize<S>(_0: &Ty, output: &mut Output<S>) -> Result<()> {
		output.write(_0.as_bytes());
		Ok(())
	}
	pub fn deserialize<'i, B: Backing<'i>>(input: &mut Input<'i, B>) -> BytesResult<Ty> {
		Ty::from_bytes(&input.exact()?).map_err(|_| InvalidEndpointId {}.into())
	}
	pub fn size_of(_0: &Ty) -> usize {
		_0.as_bytes().len()
	}
}

pub mod pds_address {
	use super::{Backing, Input, Output, Result};

	pub type Ty = crate::Address;
	pub fn serialize<S>(_0: &Ty, output: &mut Output<S>) -> Result<()> {
		_0.write(output);
		Ok(())
	}
	pub fn deserialize<'i, B: Backing<'i>>(input: &mut Input<'i, B>) -> Result<Ty> {
		Ty::read(input)
	}
	pub fn size_of(_0: &Ty) -> usize {
		_0.size()
	}
}

pub mod pds_source {
	use std::borrow::Cow;

	use super::{Backing, Input, Output, Result};

	pub type Ty = crate::Source;
	pub fn serialize<S>(_0: &Ty, output: &mut Output<S>) -> Result<()> {
		super::write_str(output, &_0.0);
		Ok(())
	}
	pub fn deserialize<'i, B: Backing<'i>>(input: &mut Input<'i, B>) -> Result<Ty> {
		Ok(crate::Source(Cow::Owned(super::read_str(input)?)))
	}
	pub fn size_of(_0: &Ty) -> usize {
		super::str_size(&_0.0)
	}
}
