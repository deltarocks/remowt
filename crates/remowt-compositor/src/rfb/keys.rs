const EXTENDED: u32 = 0x80;

/// Turns a PC scan code of set 1, with bit 7 set for the codes behind `e0`, into a Linux key code.
/// <https://github.com/rfbproto/rfbproto/blob/master/rfbproto.rst#qemu-extended-key-event-message>
pub fn from_scan_code(code: u32) -> Option<u32> {
	let code = if code & 0xff00 == 0xe000 {
		(code & 0x7f) | EXTENDED
	} else {
		code
	};
	let key = match code {
		0x01..=0x53 | 0x56..=0x58 => code,
		0x54 | 0xb7 => 99,
		0x70 => 93,
		0x73 => 89,
		0x79 => 92,
		0x7b => 94,
		0x7d => 124,
		0x90 => 165,
		0x99 => 163,
		0x9c => 96,
		0x9d => 97,
		0xa0 => 113,
		0xa2 => 164,
		0xa4 => 166,
		0xae => 114,
		0xb0 => 115,
		0xb5 => 98,
		0xb8 => 100,
		0xc6 => 119,
		0xc7 => 102,
		0xc8 => 103,
		0xc9 => 104,
		0xcb => 105,
		0xcd => 106,
		0xcf => 107,
		0xd0 => 108,
		0xd1 => 109,
		0xd2 => 110,
		0xd3 => 111,
		0xdb => 125,
		0xdc => 126,
		0xdd => 127,
		_ => return None,
	};
	Some(key)
}

#[cfg(test)]
mod tests {
	use super::from_scan_code;

	#[test]
	fn both_spellings_of_extended_codes_are_known() {
		assert_eq!(from_scan_code(0x1c), Some(28));
		assert_eq!(from_scan_code(0xd0), Some(108));
		assert_eq!(from_scan_code(0xe050), Some(108));
		assert_eq!(from_scan_code(0), None);
	}
}
