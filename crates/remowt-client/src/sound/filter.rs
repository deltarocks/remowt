use std::collections::HashMap;
use std::io;
use std::sync::Mutex;

use tokio::io::{
	AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, BufReader, BufWriter,
};
use tracing::{debug, trace};

use super::tagstruct::{Properties, Value, encode, parse};

const CONTROL: u32 = u32::MAX;
const HEADER: usize = 20;
const MAX_REQUEST: u32 = 256 << 10;
const MAX_ANSWER: u32 = 16 << 20;
const SEEK_MASK: u32 = 0xff;

const VERSION_MASK: u32 = 0xffff;
const MIN_VERSION: u32 = 13;
const ACCESS_DENIED: u32 = 1;
const ANY: u32 = u32::MAX;

const APPLICATION_NAME: &[u8] = b"application.name";
const PROPERTIES: [&[u8]; 9] = [
	APPLICATION_NAME,
	b"application.icon_name",
	b"application.id",
	b"application.version",
	b"media.artist",
	b"media.icon_name",
	b"media.name",
	b"media.role",
	b"media.title",
];

/// <https://gitlab.freedesktop.org/pulseaudio/pulseaudio/-/blob/master/src/pulsecore/native-common.h>
mod command {
	pub const ERROR: u32 = 0;
	pub const REPLY: u32 = 2;
	pub const CREATE_PLAYBACK_STREAM: u32 = 3;
	pub const DELETE_PLAYBACK_STREAM: u32 = 4;
	pub const AUTH: u32 = 8;
	pub const SET_CLIENT_NAME: u32 = 9;
	pub const LOOKUP_SINK: u32 = 10;
	pub const DRAIN_PLAYBACK_STREAM: u32 = 12;
	pub const STAT: u32 = 13;
	pub const GET_PLAYBACK_LATENCY: u32 = 14;
	pub const GET_SERVER_INFO: u32 = 20;
	pub const GET_SINK_INFO: u32 = 21;
	pub const GET_SINK_INFO_LIST: u32 = 22;
	pub const GET_SINK_INPUT_INFO: u32 = 29;
	pub const SUBSCRIBE: u32 = 35;
	pub const SET_SINK_INPUT_VOLUME: u32 = 37;
	pub const CORK_PLAYBACK_STREAM: u32 = 41;
	pub const FLUSH_PLAYBACK_STREAM: u32 = 42;
	pub const TRIGGER_PLAYBACK_STREAM: u32 = 43;
	pub const SET_PLAYBACK_STREAM_NAME: u32 = 46;
	pub const KILL_SINK_INPUT: u32 = 49;
	pub const PREBUF_PLAYBACK_STREAM: u32 = 60;
	pub const SUBSCRIBE_EVENT: u32 = 66;
	pub const SET_SINK_INPUT_MUTE: u32 = 69;
	pub const SET_PLAYBACK_STREAM_BUFFER_ATTR: u32 = 72;
	pub const UPDATE_PLAYBACK_STREAM_SAMPLE_RATE: u32 = 74;
	pub const UPDATE_PLAYBACK_STREAM_PROPLIST: u32 = 81;
	pub const UPDATE_CLIENT_PROPLIST: u32 = 82;
}

const FACILITY_MASK: u32 = 0xf;
const FACILITY_SINK: u32 = 0;
const FACILITY_SINK_INPUT: u32 = 2;
const FACILITY_SERVER: u32 = 7;

#[derive(Debug, PartialEq, Eq)]
enum Verdict {
	Pass(Vec<u8>),
	Answer(Vec<u8>),
	Drop,
	End(&'static str),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Asked {
	Auth,
	ServerInfo,
	Stream,
}

pub(super) struct Filter {
	host: String,
	name: Vec<u8>,
	authenticated: bool,
	asked: HashMap<u32, Asked>,
	streams: HashMap<u32, u32>,
}

impl Filter {
	pub(super) fn new(host: &str) -> Self {
		Self {
			host: host.to_owned(),
			name: format!("[{host}]\0").into_bytes(),
			authenticated: false,
			asked: HashMap::new(),
			streams: HashMap::new(),
		}
	}

	fn owns(&self, sink_input: &Value) -> bool {
		matches!(sink_input, Value::U32(index) if self.streams.values().any(|own| own == index))
	}

	fn label(&self, properties: &mut Properties) {
		properties.retain(|(key, _)| PROPERTIES.contains(&key.as_slice()));
		for (key, value) in properties {
			if key == APPLICATION_NAME {
				let mut labelled = format!("[{}] ", self.host).into_bytes();
				labelled.append(value);
				*value = labelled;
			}
		}
	}

	fn label_client(&mut self, properties: &mut Properties) {
		self.label(properties);
		match properties.iter().find(|(key, _)| key == APPLICATION_NAME) {
			Some((_, name)) => self.name = name.clone(),
			None => properties.push((APPLICATION_NAME.to_vec(), self.name.clone())),
		}
	}

	fn request(&mut self, message: &[u8]) -> Verdict {
		let Some(mut values) = parse(message) else {
			return Verdict::End("a malformed request");
		};
		let [Value::U32(command), Value::U32(tag), arguments @ ..] = values.as_mut_slice() else {
			return Verdict::End("a request without a command");
		};
		let (command, tag) = (*command, *tag);
		trace!(command, ?arguments, "sound request");
		if self.authenticated == (command == command::AUTH) {
			return Verdict::End("a request out of order");
		}
		let allowed = match (command, arguments) {
			(command::AUTH, [Value::U32(version), Value::Arbitrary(_)]) => {
				*version &= VERSION_MASK;
				if *version < MIN_VERSION {
					return Verdict::End("a client that is too old");
				}
				self.authenticated = true;
				self.asked.insert(tag, Asked::Auth);
				true
			}
			(command::SET_CLIENT_NAME, [Value::Properties(properties)])
			| (command::UPDATE_CLIENT_PROPLIST, [Value::U32(_), Value::Properties(properties)]) => {
				self.label_client(properties);
				true
			}
			(
				command::UPDATE_PLAYBACK_STREAM_PROPLIST,
				[Value::U32(_), Value::U32(_), Value::Properties(properties)],
			) => {
				self.label(properties);
				true
			}
			(
				command::CREATE_PLAYBACK_STREAM,
				[
					Value::Other(b'a', _),
					Value::Other(b'm', _),
					Value::U32(sink),
					Value::String(sink_name),
					rest @ ..,
				],
			) => {
				*sink = ANY;
				*sink_name = None;
				for value in rest {
					if let Value::Properties(properties) = value {
						self.label(properties);
					}
				}
				self.asked.insert(tag, Asked::Stream);
				true
			}
			(command::GET_SERVER_INFO, []) => {
				self.asked.insert(tag, Asked::ServerInfo);
				true
			}
			(
				command::GET_SINK_INPUT_INFO
				| command::SET_SINK_INPUT_VOLUME
				| command::SET_SINK_INPUT_MUTE
				| command::KILL_SINK_INPUT,
				[sink_input, ..],
			) => self.owns(sink_input),
			(command::DELETE_PLAYBACK_STREAM, [Value::U32(channel)]) => {
				self.streams.remove(channel);
				true
			}
			(
				command::LOOKUP_SINK
				| command::DRAIN_PLAYBACK_STREAM
				| command::STAT
				| command::GET_PLAYBACK_LATENCY
				| command::GET_SINK_INFO
				| command::GET_SINK_INFO_LIST
				| command::SUBSCRIBE
				| command::CORK_PLAYBACK_STREAM
				| command::FLUSH_PLAYBACK_STREAM
				| command::TRIGGER_PLAYBACK_STREAM
				| command::SET_PLAYBACK_STREAM_NAME
				| command::PREBUF_PLAYBACK_STREAM
				| command::SET_PLAYBACK_STREAM_BUFFER_ATTR
				| command::UPDATE_PLAYBACK_STREAM_SAMPLE_RATE,
				_,
			) => true,
			_ => false,
		};
		if allowed {
			Verdict::Pass(encode(&values))
		} else {
			debug!(command, "refused a sound request");
			Verdict::Answer(encode(&[
				Value::U32(command::ERROR),
				Value::U32(tag),
				Value::U32(ACCESS_DENIED),
			]))
		}
	}

	fn answer(&mut self, message: Vec<u8>) -> Verdict {
		let Some(mut values) = parse(&message) else {
			return Verdict::End("a malformed answer");
		};
		let [Value::U32(command), Value::U32(tag), arguments @ ..] = values.as_mut_slice() else {
			return Verdict::End("an answer without a command");
		};
		match *command {
			command::REPLY => match (self.asked.remove(tag), arguments) {
				(Some(Asked::Auth), [Value::U32(version), ..]) => *version &= VERSION_MASK,
				(Some(Asked::Stream), [Value::U32(channel), Value::U32(sink_input), ..]) => {
					self.streams.insert(*channel, *sink_input);
				}
				(Some(Asked::ServerInfo), [_, _, user, machine, _, _, source, ..]) => {
					for private in [user, machine, source] {
						*private = Value::String(Some(Vec::new()));
					}
				}
				(Some(_), _) => return Verdict::End("an unexpected answer"),
				(None, _) => return Verdict::Pass(message),
			},
			command::ERROR => {
				self.asked.remove(tag);
				return Verdict::Pass(message);
			}
			command::SUBSCRIBE_EVENT => {
				let shown = match arguments {
					[Value::U32(event), index] => match *event & FACILITY_MASK {
						FACILITY_SINK | FACILITY_SERVER => true,
						FACILITY_SINK_INPUT => self.owns(index),
						_ => false,
					},
					_ => false,
				};
				return if shown {
					Verdict::Pass(message)
				} else {
					Verdict::Drop
				};
			}
			_ => return Verdict::Pass(message),
		}
		Verdict::Pass(encode(&values))
	}
}

fn ended(reason: &str) -> io::Error {
	io::Error::new(io::ErrorKind::InvalidData, reason)
}

struct Header([u32; HEADER / 4]);

impl Header {
	async fn read(from: &mut (impl AsyncRead + Unpin)) -> io::Result<Option<Self>> {
		let mut bytes = [0; HEADER];
		match from.read_exact(&mut bytes).await {
			Ok(_) => {}
			Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
			Err(e) => return Err(e),
		}
		let mut words = [0; HEADER / 4];
		for (word, bytes) in words.iter_mut().zip(bytes.chunks_exact(4)) {
			*word = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
		}
		Ok(Some(Self(words)))
	}

	fn control(len: usize) -> Self {
		Self([len as u32, CONTROL, 0, 0, 0])
	}

	fn len(&self) -> u32 {
		self.0[0]
	}

	fn is_control(&self) -> bool {
		self.0[1] == CONTROL
	}

	fn flags(&self) -> u32 {
		self.0[4]
	}

	async fn write(&self, to: &mut (impl AsyncWrite + Unpin)) -> io::Result<()> {
		for word in self.0 {
			to.write_all(&word.to_be_bytes()).await?;
		}
		Ok(())
	}
}

async fn write_message(to: &mut (impl AsyncWrite + Unpin), message: &[u8]) -> io::Result<()> {
	Header::control(message.len()).write(to).await?;
	to.write_all(message).await?;
	to.flush().await
}

pub(super) async fn serve(
	host: &str,
	client: impl AsyncRead + AsyncWrite,
	server: impl AsyncRead + AsyncWrite,
) -> io::Result<()> {
	let filter = Mutex::new(Filter::new(host));
	let (from_client, to_client) = tokio::io::split(client);
	let (from_server, to_server) = tokio::io::split(server);
	let mut from_client = BufReader::new(from_client);
	let mut from_server = BufReader::new(from_server);
	let mut to_server = BufWriter::new(to_server);
	let to_client = tokio::sync::Mutex::new(BufWriter::new(to_client));

	let requests = async {
		while let Some(header) = Header::read(&mut from_client).await? {
			if !header.is_control() {
				if header.flags() & !SEEK_MASK != 0 || header.len() > MAX_ANSWER {
					return Err(ended("shared memory or an oversized block"));
				}
				header.write(&mut to_server).await?;
				let len = u64::from(header.len());
				let copied =
					tokio::io::copy(&mut (&mut from_client).take(len), &mut to_server).await?;
				if copied != len {
					return Ok(());
				}
				to_server.flush().await?;
				continue;
			}
			if header.flags() != 0 || header.len() > MAX_REQUEST {
				return Err(ended("an oversized request"));
			}
			let mut message = vec![0; header.len() as usize];
			from_client.read_exact(&mut message).await?;
			let verdict = filter.lock().expect("not poisoned").request(&message);
			match verdict {
				Verdict::Pass(message) => write_message(&mut to_server, &message).await?,
				Verdict::Answer(message) => {
					write_message(&mut *to_client.lock().await, &message).await?;
				}
				Verdict::Drop => {}
				Verdict::End(reason) => return Err(ended(reason)),
			}
		}
		Ok(())
	};
	let answers = async {
		while let Some(header) = Header::read(&mut from_server).await? {
			if !header.is_control() || header.flags() != 0 || header.len() > MAX_ANSWER {
				return Err(ended("the server sent recorded sound or shared memory"));
			}
			let mut message = vec![0; header.len() as usize];
			from_server.read_exact(&mut message).await?;
			let verdict = filter.lock().expect("not poisoned").answer(message);
			match verdict {
				Verdict::Pass(message) => {
					write_message(&mut *to_client.lock().await, &message).await?;
				}
				Verdict::Answer(_) | Verdict::Drop => {}
				Verdict::End(reason) => return Err(ended(reason)),
			}
		}
		Ok(())
	};
	tokio::select! {
		result = requests => result,
		result = answers => result,
	}
}

#[cfg(test)]
mod tests {
	use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, DuplexStream, duplex};

	use super::{Filter, HEADER, Value, Verdict, command, encode, parse, serve, write_message};

	const DENIED: u32 = 1;

	fn message(command: u32, tag: u32, arguments: &[Value]) -> Vec<u8> {
		let mut values = vec![Value::U32(command), Value::U32(tag)];
		values.extend_from_slice(arguments);
		encode(&values)
	}

	fn text(text: &str) -> Vec<u8> {
		text.as_bytes().to_vec()
	}

	fn passed(verdict: Verdict) -> Vec<Value> {
		match verdict {
			Verdict::Pass(message) => parse(&message).expect("valid")[2..].to_vec(),
			other => panic!("not passed: {other:?}"),
		}
	}

	fn denied(verdict: &Verdict, tag: u32) -> bool {
		*verdict == Verdict::Answer(message(command::ERROR, tag, &[Value::U32(DENIED)]))
	}

	fn authenticated() -> Filter {
		let mut filter = Filter::new("far");
		let auth = [Value::U32(0xc000_0023), Value::Arbitrary(vec![0; 256])];
		let sent = passed(filter.request(&message(command::AUTH, 0, &auth)));
		assert_eq!(sent[0], Value::U32(0x23), "no shared memory is offered");
		let answer = message(command::REPLY, 0, &[Value::U32(0xc000_0023)]);
		assert_eq!(passed(filter.answer(answer)), [Value::U32(0x23)]);
		filter
	}

	fn stream(properties: &[(&str, &str)]) -> Vec<Value> {
		vec![
			Value::Other(b'a', vec![3, 2, 0, 0, 0xac, 0x44]),
			Value::Other(b'm', vec![2, 1, 2]),
			Value::U32(5),
			Value::String(Some(text("chosen"))),
			Value::Properties(
				properties
					.iter()
					.map(|(k, v)| (text(k), text(&format!("{v}\0"))))
					.collect(),
			),
		]
	}

	fn play(filter: &mut Filter, tag: u32, channel: u32, sink_input: u32) {
		passed(filter.request(&message(command::CREATE_PLAYBACK_STREAM, tag, &stream(&[]))));
		let created = [Value::U32(channel), Value::U32(sink_input), Value::U32(0)];
		passed(filter.answer(message(command::REPLY, tag, &created)));
	}

	async fn received(from: &mut DuplexStream) -> (u32, Vec<u8>) {
		let mut header = [0; HEADER];
		from.read_exact(&mut header).await.expect("header");
		let word = |at: usize| u32::from_be_bytes(header[at..at + 4].try_into().expect("four"));
		let mut content = vec![0; word(0) as usize];
		from.read_exact(&mut content).await.expect("content");
		(word(4), content)
	}

	async fn block(to: &mut DuplexStream, flags: u32, content: &[u8]) {
		for word in [content.len() as u32, 0, 0, 0, flags] {
			to.write_all(&word.to_be_bytes()).await.expect("header");
		}
		to.write_all(content).await.expect("content");
	}

	#[tokio::test]
	async fn sound_passes_and_shared_memory_ends_the_connection() {
		let (mut client, client_end) = duplex(1 << 16);
		let (mut server, server_end) = duplex(1 << 16);
		let served = tokio::spawn(async move { serve("far", client_end, server_end).await });

		let auth = [Value::U32(35), Value::Arbitrary(vec![0; 256])];
		let auth = message(command::AUTH, 0, &auth);
		write_message(&mut client, &auth).await.expect("sent");
		assert_eq!(received(&mut server).await, (u32::MAX, auth));

		let record = message(5, 1, &stream(&[]));
		write_message(&mut client, &record).await.expect("sent");
		let refused = message(command::ERROR, 1, &[Value::U32(DENIED)]);
		assert_eq!(received(&mut client).await, (u32::MAX, refused));

		block(&mut client, 0, &[7; 5000]).await;
		assert_eq!(received(&mut server).await, (0, vec![7; 5000]));

		block(&mut client, 0x8000_0000, &[0; 16]).await;
		assert!(served.await.expect("not panicked").is_err());
	}

	#[test]
	fn nothing_is_served_before_authentication() {
		let mut filter = Filter::new("far");
		let early = filter.request(&message(command::GET_SERVER_INFO, 0, &[]));
		assert!(matches!(early, Verdict::End(_)));
	}

	#[test]
	fn everything_but_playback_is_refused() {
		let mut filter = authenticated();
		let playback = [
			3, 4, 9, 10, 12, 13, 14, 20, 21, 22, 29, 35, 37, 41, 42, 43, 46, 49, 60, 69, 72, 74,
			81, 82,
		];
		for command in (0..200).filter(|c| *c != command::AUTH && !playback.contains(c)) {
			let verdict = filter.request(&message(command, command, &stream(&[])));
			assert!(denied(&verdict, command), "{command}: {verdict:?}");
		}
	}

	#[test]
	fn streams_are_labelled_and_cannot_choose_devices_or_routes() {
		let mut filter = authenticated();
		let wanted = stream(&[
			("media.name", "song"),
			("application.name", "player"),
			("filter.want", "echo-cancel"),
			("target.object", "secret"),
		]);
		let sent = passed(filter.request(&message(command::CREATE_PLAYBACK_STREAM, 1, &wanted)));
		assert_eq!(sent[2..4], [Value::U32(u32::MAX), Value::String(None)]);
		let kept = vec![
			(text("media.name"), text("song\0")),
			(text("application.name"), text("[far] player\0")),
		];
		assert_eq!(sent[4], Value::Properties(kept));
	}

	#[test]
	fn a_client_always_has_a_label() {
		let mut filter = authenticated();
		let nameless = [Value::Properties(vec![])];
		let sent = passed(filter.request(&message(command::SET_CLIENT_NAME, 1, &nameless)));
		let label = vec![(text("application.name"), text("[far]\0"))];
		assert_eq!(sent, [Value::Properties(label)]);
	}

	#[test]
	fn only_own_streams_are_controlled_and_announced() {
		let mut filter = authenticated();
		play(&mut filter, 1, 0, 77);
		for (sink_input, own) in [(77, true), (78, false)] {
			let mute = [Value::U32(sink_input), Value::Other(b'1', vec![])];
			let verdict = filter.request(&message(command::SET_SINK_INPUT_MUTE, 2, &mute));
			assert_eq!(denied(&verdict, 2), !own);
			let changed = [Value::U32(0x12), Value::U32(sink_input)];
			let event = filter.answer(message(command::SUBSCRIBE_EVENT, u32::MAX, &changed));
			assert_eq!(event == Verdict::Drop, !own);
		}
		let microphone = [Value::U32(0x11), Value::U32(1)];
		let event = filter.answer(message(command::SUBSCRIBE_EVENT, u32::MAX, &microphone));
		assert_eq!(event, Verdict::Drop);

		passed(filter.request(&message(
			command::DELETE_PLAYBACK_STREAM,
			3,
			&[Value::U32(0)],
		)));
		let late = message(command::KILL_SINK_INPUT, 4, &[Value::U32(77)]);
		assert!(denied(&filter.request(&late), 4));
	}

	#[test]
	fn the_users_names_are_not_told() {
		let mut filter = authenticated();
		passed(filter.request(&message(command::GET_SERVER_INFO, 1, &[])));
		let string = |s| Value::String(Some(text(s)));
		let info = [
			string("PulseAudio"),
			string("15"),
			string("user"),
			string("machine"),
			Value::Other(b'a', vec![3, 2, 0, 0, 0xac, 0x44]),
			string("speakers"),
			string("microphone"),
			Value::U32(1),
		];
		let told = passed(filter.answer(message(command::REPLY, 1, &info)));
		assert_eq!(told[2..4], [string(""), string("")]);
		assert_eq!(told[5..7], [string("speakers"), string("")]);
	}
}
