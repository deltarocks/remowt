use std::collections::BTreeMap;

pub(super) fn command_line(program: &str, args: &[String]) -> String {
	let mut line = String::new();
	if program.contains([' ', '\t']) {
		line.push('"');
		line.push_str(program);
		line.push('"');
	} else {
		line.push_str(program);
	}
	for arg in args {
		line.push(' ');
		quote(arg, &mut line);
	}
	line
}

fn quote(arg: &str, line: &mut String) {
	if !arg.is_empty() && !arg.contains([' ', '\t', '\n', '\x0b', '"']) {
		line.push_str(arg);
		return;
	}
	line.push('"');
	let mut backslashes = 0;
	for c in arg.chars() {
		if c == '\\' {
			backslashes += 1;
		} else {
			if c == '"' {
				line.extend(std::iter::repeat_n('\\', backslashes + 1));
			}
			backslashes = 0;
		}
		line.push(c);
	}
	line.extend(std::iter::repeat_n('\\', backslashes));
	line.push('"');
}

pub(super) fn environment_block(
	base: impl IntoIterator<Item = (String, String)>,
	set: impl IntoIterator<Item = (String, String)>,
) -> Vec<u16> {
	let mut vars = BTreeMap::new();
	for (key, value) in base.into_iter().chain(set) {
		vars.insert(key.to_uppercase(), (key, value));
	}
	let mut block = Vec::new();
	for (key, value) in vars.into_values() {
		block.extend(key.encode_utf16());
		block.push(u16::from(b'='));
		block.extend(value.encode_utf16());
		block.push(0);
	}
	if block.is_empty() {
		block.push(0);
	}
	block.push(0);
	block
}

#[cfg(test)]
mod tests {
	use super::{command_line, environment_block};

	fn args(args: &[&str]) -> Vec<String> {
		args.iter().map(|a| (*a).to_owned()).collect()
	}

	#[test]
	fn plain_arguments_stay_as_they_are() {
		assert_eq!(
			command_line("pwsh.exe", &args(&["-NoLogo", "-File", r"C:\x\y.ps1"])),
			r"pwsh.exe -NoLogo -File C:\x\y.ps1"
		);
	}

	#[test]
	fn a_program_with_a_space_is_quoted() {
		assert_eq!(
			command_line(r"C:\Program Files\Git\bin\bash.exe", &args(&["-l"])),
			r#""C:\Program Files\Git\bin\bash.exe" -l"#
		);
	}

	#[test]
	fn arguments_are_quoted_as_the_c_runtime_reads_them() {
		assert_eq!(
			command_line(
				"x",
				&args(&[
					"",
					"a b",
					r#"say "hi""#,
					r"C:\dir\",
					r#"a\"b"#,
					r"\\server\share"
				])
			),
			r#"x "" "a b" "say \"hi\"" C:\dir\ "a\\\"b" \\server\share"#
		);
		assert_eq!(command_line("x", &args(&[r"C:\a b\"])), r#"x "C:\a b\\""#);
	}

	fn decoded(block: &[u16]) -> Vec<String> {
		assert_eq!(block.last(), Some(&0));
		let text = String::from_utf16(&block[..block.len() - 1]).expect("utf-16");
		text.split_terminator('\0').map(str::to_owned).collect()
	}

	#[test]
	fn the_environment_is_sorted_and_set_values_win_whatever_their_case() {
		let base = [("Path", r"C:\Windows"), ("TERM", "dumb"), ("=C:", r"C:\x")]
			.map(|(k, v)| (k.to_owned(), v.to_owned()));
		let set = [("term", "xterm-256color"), ("CARGO_HOME", r"D:\cargo")]
			.map(|(k, v)| (k.to_owned(), v.to_owned()));
		assert_eq!(
			decoded(&environment_block(base, set)),
			[
				r"=C:=C:\x",
				r"CARGO_HOME=D:\cargo",
				r"Path=C:\Windows",
				"term=xterm-256color"
			]
		);
	}

	#[test]
	fn an_empty_environment_ends_with_two_nuls() {
		assert_eq!(environment_block([], []), [0, 0]);
	}
}
