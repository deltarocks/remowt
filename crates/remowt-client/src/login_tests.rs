use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use remowt_link_shared::generated::remowt::prompt::Cancelled;
use remowt_ui_prompt::{Error, Prompt, Prompter, Result as PromptResult};
use russh::keys::key::safe_rng;
use russh::keys::signature::Signer as _;
use russh::keys::ssh_key::{LineEnding, Signature};
use russh::keys::{Algorithm, HashAlg, PrivateKey, PublicKey, PublicKeyBase64 as _};
use russh::server::{self, Auth, PublicKeyOffer, Response, VerifiedPublicKey};
use russh::{MethodKind, MethodSet};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{TcpListener, UnixListener, UnixStream};

use super::Login;
use crate::{SshOptions, SshTarget, dial_ssh};

#[derive(Clone, Default)]
struct Script {
	answers: Arc<Mutex<VecDeque<Option<&'static str>>>>,
	asked: Arc<Mutex<Vec<(Prompt, bool)>>>,
	wait: Duration,
}

impl Script {
	fn new(answers: &[Option<&'static str>]) -> Self {
		Self {
			answers: Arc::new(Mutex::new(answers.iter().copied().collect())),
			..Self::default()
		}
	}

	fn titles(&self) -> Vec<String> {
		let asked = self.asked.lock().unwrap();
		asked.iter().map(|(p, _)| p.title.clone()).collect()
	}
}

impl Prompter for Script {
	async fn prompt_enum(&self, prompt: &Prompt, variants: &[&str]) -> PromptResult<u32> {
		let answer = self.prompt_text(prompt, true).await?;
		let chosen = variants.iter().position(|v| *v == answer);
		Ok(chosen.unwrap() as u32)
	}

	async fn prompt_text(&self, prompt: &Prompt, echo: bool) -> PromptResult<String> {
		tokio::time::sleep(self.wait).await;
		self.asked.lock().unwrap().push((prompt.clone(), echo));
		let answer = self.answers.lock().unwrap().pop_front();
		match answer.expect("a prompt that the test doesn't expect") {
			Some(answer) => Ok(answer.to_owned()),
			None => Err(Error::Cancelled(Cancelled {})),
		}
	}

	async fn display_text(&self, _: &Prompt, _: bool) -> PromptResult<()> {
		unreachable!()
	}
}

#[derive(Clone, Default)]
struct Rules {
	key: Option<PublicKey>,
	then: Option<MethodKind>,
	password: Option<&'static str>,
	code: Option<&'static str>,
	grace: Option<Duration>,
}

impl Rules {
	fn methods(&self) -> MethodSet {
		let mut methods = MethodSet::empty();
		if self.key.is_some() {
			methods.push(MethodKind::PublicKey);
		}
		if self.password.is_some() {
			methods.push(MethodKind::Password);
		}
		if self.code.is_some() {
			methods.push(MethodKind::KeyboardInteractive);
		}
		methods
	}
}

impl server::Handler for Rules {
	type Error = russh::Error;

	async fn auth_password(&mut self, _: &str, password: &str) -> Result<Auth, Self::Error> {
		Ok(if self.password == Some(password) {
			Auth::Accept
		} else {
			Auth::Reject {
				proceed_with_methods: Some(self.methods()),
				partial_success: false,
			}
		})
	}

	async fn auth_publickey_offered(
		&mut self,
		_: &str,
		offer: PublicKeyOffer<'_>,
	) -> Result<Auth, Self::Error> {
		let known = self.key.as_ref().map(PublicKey::key_data);
		Ok(if known == Some(offer.public_key.key_data()) {
			Auth::Accept
		} else {
			Auth::reject()
		})
	}

	async fn auth_publickey(
		&mut self,
		_: &str,
		_: VerifiedPublicKey<'_>,
	) -> Result<Auth, Self::Error> {
		Ok(match self.then {
			None => Auth::Accept,
			Some(then) => Auth::Reject {
				proceed_with_methods: Some(MethodSet::from(&[then][..])),
				partial_success: true,
			},
		})
	}

	async fn auth_keyboard_interactive<'a>(
		&'a mut self,
		_: &str,
		_: &str,
		response: Option<Response<'a>>,
	) -> Result<Auth, Self::Error> {
		let Some(response) = response else {
			return Ok(Auth::Partial {
				name: "".into(),
				instructions: "From your phone".into(),
				prompts: vec![("Code: ".into(), false)].into(),
			});
		};
		let given: Vec<_> = response.collect();
		let right = self.code.map(str::as_bytes);
		Ok(if given.first().map(AsRef::as_ref) == right {
			Auth::Accept
		} else {
			Auth::reject()
		})
	}
}

fn new_key() -> PrivateKey {
	PrivateKey::random(&mut safe_rng(), Algorithm::Ed25519).unwrap()
}

fn locked(dir: &Path, name: &str, key: &PrivateKey, passphrase: &str) -> PathBuf {
	let path = dir.join(name);
	key.encrypt(&mut safe_rng(), passphrase)
		.unwrap()
		.write_openssh_file(&path, LineEnding::LF)
		.unwrap();
	path
}

struct Rig {
	target: SshTarget,
	_dir: TempDir,
}

impl Rig {
	async fn new(
		rules: Rules,
		script: Option<Script>,
		keys: Vec<PathBuf>,
		agent: Option<PathBuf>,
	) -> Self {
		let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
		let port = listener.local_addr().unwrap().port();
		let host_key = new_key();
		let dir = tempfile::tempdir().unwrap();
		let known_hosts = dir.path().join("known_hosts");
		let line = format!(
			"[127.0.0.1]:{port} ssh-ed25519 {}\n",
			host_key.public_key().public_key_base64()
		);
		std::fs::write(&known_hosts, line).unwrap();
		let mut config = server::Config::default();
		config.keys = vec![host_key];
		config.methods = rules.methods();
		config.auth_rejection_time = Duration::ZERO;
		config.inactivity_timeout = rules.grace;
		let config = Arc::new(config);
		tokio::spawn(async move {
			while let Ok((stream, _)) = listener.accept().await {
				let session = server::run_stream(config.clone(), stream, rules.clone()).await;
				tokio::spawn(async move { session.unwrap().await });
			}
		});
		let mut login = Login::new(
			"op".to_owned(),
			"web-1".to_owned(),
			None,
			Some(keys),
			false,
			script.map(|script| Arc::new(script) as _),
			Arc::default(),
		);
		login.agent = agent;
		Self {
			target: SshTarget {
				hostname: "127.0.0.1".to_owned(),
				port,
				login,
				options: SshOptions {
					known_hosts: Some(known_hosts),
					..SshOptions::default()
				},
			},
			_dir: dir,
		}
	}

	async fn dial(&self) -> anyhow::Result<()> {
		let subs = Arc::new(Mutex::new(HashMap::new()));
		dial_ssh(&self.target, subs).await.map(drop)
	}
}

#[tokio::test]
async fn asks_for_the_passphrase_of_the_key_that_the_server_takes_and_only_once() {
	let dir = tempfile::tempdir().unwrap();
	let key = new_key();
	let other = locked(dir.path(), "other", &new_key(), "other");
	let right = locked(dir.path(), "right", &key, "open");
	let script = Script::new(&[Some("wrong"), Some("open")]);
	let rules = Rules {
		key: Some(key.public_key().clone()),
		..Rules::default()
	};
	let rig = Rig::new(
		rules,
		Some(script.clone()),
		vec![other, right.clone()],
		None,
	)
	.await;

	rig.dial().await.unwrap();
	rig.dial().await.unwrap();

	assert_eq!(script.titles(), ["Passphrase", "Passphrase"]);
	let asked = script.asked.lock().unwrap();
	assert!(asked.iter().all(|(_, echo)| !echo));
	assert_eq!(asked[1].0.source[0].0, "ssh login: web-1");
	assert_eq!(asked[1].0.details[1].value, right.display().to_string());
	assert_ne!(asked[0].0.message, asked[1].0.message);
}

#[tokio::test]
async fn asks_for_the_password_again_when_it_is_wrong_and_keeps_the_right_one() {
	let script = Script::new(&[Some("wrong"), Some("right")]);
	let rules = Rules {
		password: Some("right"),
		..Rules::default()
	};
	let rig = Rig::new(rules, Some(script.clone()), vec![], None).await;

	rig.dial().await.unwrap();
	rig.dial().await.unwrap();

	assert_eq!(script.titles(), ["Password", "Password"]);
}

#[tokio::test]
async fn hosts_that_take_the_same_key_ask_once() {
	let dir = tempfile::tempdir().unwrap();
	let key = new_key();
	let path = locked(dir.path(), "key", &key, "open");
	let script = Script::new(&[Some("open")]);
	let rules = Rules {
		key: Some(key.public_key().clone()),
		..Rules::default()
	};
	let one = Rig::new(
		rules.clone(),
		Some(script.clone()),
		vec![path.clone()],
		None,
	)
	.await;
	let mut other = Rig::new(rules, Some(script.clone()), vec![path], None).await;
	other.target.login.unlocked = one.target.login.unlocked.clone();

	tokio::try_join!(one.dial(), other.dial()).unwrap();

	assert_eq!(script.titles().len(), 1);
}

#[tokio::test]
async fn gives_up_after_three_passwords() {
	let script = Script::new(&[Some("a"), Some("b"), Some("c")]);
	let rules = Rules {
		password: Some("right"),
		..Rules::default()
	};
	let rig = Rig::new(rules, Some(script.clone()), vec![], None).await;

	let e = rig.dial().await.unwrap_err();

	assert!(
		format!("{e:#}").contains("authentication as op failed"),
		"{e:#}"
	);
	assert_eq!(script.titles().len(), 3);
}

#[tokio::test]
async fn a_cancelled_prompt_ends_the_login() {
	let script = Script::new(&[None]);
	let rules = Rules {
		password: Some("right"),
		..Rules::default()
	};
	let rig = Rig::new(rules, Some(script.clone()), vec![], None).await;

	let e = rig.dial().await.unwrap_err();

	assert!(format!("{e:#}").contains("cancelled"), "{e:#}");
	assert_eq!(script.titles().len(), 1);
}

#[tokio::test]
async fn asks_what_the_server_asks_after_the_key() {
	let dir = tempfile::tempdir().unwrap();
	let key = new_key();
	let path = locked(dir.path(), "key", &key, "open");
	let script = Script::new(&[Some("open"), Some("123456")]);
	let rules = Rules {
		key: Some(key.public_key().clone()),
		then: Some(MethodKind::KeyboardInteractive),
		code: Some("123456"),
		..Rules::default()
	};
	let rig = Rig::new(rules, Some(script.clone()), vec![path], None).await;

	rig.dial().await.unwrap();

	assert_eq!(script.titles(), ["Passphrase", "Code"]);
	let asked = script.asked.lock().unwrap();
	assert!(asked[1].0.message.contains("From your phone"));
}

#[tokio::test]
async fn an_answer_that_took_too_long_is_used_on_a_new_connection() {
	let dir = tempfile::tempdir().unwrap();
	let key = new_key();
	let path = locked(dir.path(), "key", &key, "open");
	let by_key = Rules {
		key: Some(key.public_key().clone()),
		..Rules::default()
	};
	let by_password = Rules {
		password: Some("open"),
		..Rules::default()
	};
	for rules in [by_key, by_password] {
		let script = Script {
			wait: Duration::from_millis(1500),
			..Script::new(&[Some("open")])
		};
		let rules = Rules {
			grace: Some(Duration::from_millis(500)),
			..rules
		};
		let rig = Rig::new(rules, Some(script.clone()), vec![path.clone()], None).await;

		rig.dial().await.unwrap();

		assert_eq!(script.titles().len(), 1);
	}
}

#[tokio::test]
async fn without_anyone_to_ask_the_login_fails() {
	let dir = tempfile::tempdir().unwrap();
	let key = new_key();
	let path = locked(dir.path(), "key", &key, "open");
	let rules = Rules {
		key: Some(key.public_key().clone()),
		password: Some("right"),
		..Rules::default()
	};
	let rig = Rig::new(rules, None, vec![path], None).await;

	let e = rig.dial().await.unwrap_err();

	assert!(
		format!("{e:#}").contains("authentication as op failed"),
		"{e:#}"
	);
}

#[tokio::test]
async fn an_unknown_host_key_is_saved_when_the_user_takes_it() {
	let rules = Rules {
		password: Some("right"),
		..Rules::default()
	};
	let script = Script::new(&[Some("No"), Some("Yes"), Some("right")]);
	let rig = Rig::new(rules, Some(script.clone()), vec![], None).await;
	let known_hosts = rig.target.options.known_hosts.clone().unwrap();
	let host_key = std::fs::read_to_string(&known_hosts).unwrap();
	std::fs::write(&known_hosts, "").unwrap();

	let e = rig.dial().await.unwrap_err();
	assert!(format!("{e:#}").contains("refused"), "{e:#}");
	assert_eq!(std::fs::read_to_string(&known_hosts).unwrap(), "");
	rig.dial().await.unwrap();
	rig.dial().await.unwrap();

	assert_eq!(std::fs::read_to_string(&known_hosts).unwrap(), host_key);
	let title = "Unknown host key";
	assert_eq!(script.titles(), [title, title, "Password"]);
}

#[tokio::test]
async fn a_changed_or_revoked_host_key_and_strict_checking_never_ask() {
	let rules = Rules {
		password: Some("right"),
		..Rules::default()
	};
	let script = Script::new(&[]);
	let mut rig = Rig::new(rules, Some(script.clone()), vec![], None).await;
	let known_hosts = rig.target.options.known_hosts.clone().unwrap();
	let host_key = std::fs::read_to_string(&known_hosts).unwrap();
	let host = host_key.split(' ').next().unwrap();
	let other = new_key().public_key().public_key_base64();

	for line in [
		format!("{host} ssh-ed25519 {other}\n"),
		format!("@revoked {host_key}"),
	] {
		std::fs::write(&known_hosts, line).unwrap();
		let e = rig.dial().await.unwrap_err();
		assert!(format!("{e:#}").contains("known_hosts"), "{e:#}");
	}
	rig.target.login.strict = true;
	std::fs::write(&known_hosts, "").unwrap();
	rig.dial().await.unwrap_err();

	assert!(script.titles().is_empty());
}

struct GpgHome(TempDir);

impl GpgHome {
	fn run(&self, program: &str, args: &[&str]) -> String {
		let output = std::process::Command::new(program)
			.env("GNUPGHOME", self.0.path())
			.args(args)
			.output()
			.unwrap();
		assert!(output.status.success(), "{output:?}");
		String::from_utf8(output.stdout).unwrap()
	}

	fn new(algorithm: &str) -> (Self, PathBuf, PublicKey) {
		let home = Self(remowt_link_shared::socket::private_dir("remowt-test.").unwrap());
		let write =
			|name: &str, text: &str| std::fs::write(home.0.path().join(name), text).unwrap();
		write(
			"gpg-agent.conf",
			"enable-ssh-support\npinentry-program /no/pinentry\n",
		);
		home.run(
			"gpg",
			&[
				"--batch",
				"--pinentry-mode",
				"loopback",
				"--passphrase",
				"50% open",
				"--quick-gen-key",
				"Ops <ops@example.com>",
				algorithm,
				"auth",
				"never",
			],
		);
		let listing = home.run("gpg", &["--batch", "--with-colons", "--with-keygrip", "-K"]);
		let field = |record: &str| {
			let line = listing.lines().find(|line| line.starts_with(record));
			line.unwrap().split(':').nth(9).unwrap().to_owned()
		};
		write("sshcontrol", &format!("{}\n", field("grp")));
		let public = home.run("gpg", &["--export-ssh-key", &format!("{}!", field("fpr"))]);
		home.run("gpgconf", &["--kill", "gpg-agent"]);
		home.run("gpgconf", &["--launch", "gpg-agent"]);
		let socket = home.run("gpgconf", &["--list-dirs", "agent-ssh-socket"]);
		let public = PublicKey::from_openssh(public.trim()).unwrap();
		(home, PathBuf::from(socket.trim()), public)
	}
}

impl Drop for GpgHome {
	fn drop(&mut self) {
		for args in [["--kill", "all"].as_slice(), &["--remove-socketdir"]] {
			let _ = std::process::Command::new("gpgconf")
				.env("GNUPGHOME", self.0.path())
				.args(args)
				.status();
		}
	}
}

#[tokio::test]
async fn asks_for_the_passphrase_of_a_key_in_gpg_agent() {
	for algorithm in ["ed25519", "rsa2048", "nistp256", "nistp384", "nistp521"] {
		let (_home, socket, public) = GpgHome::new(algorithm);
		let script = Script::new(&[Some("wrong"), Some("50% open")]);
		let rules = Rules {
			key: Some(public),
			..Rules::default()
		};
		let rig = Rig::new(rules, Some(script.clone()), vec![], Some(socket)).await;

		rig.dial()
			.await
			.unwrap_or_else(|e| panic!("{algorithm}: {e:#}"));
		rig.dial()
			.await
			.unwrap_or_else(|e| panic!("{algorithm}: {e:#}"));

		assert_eq!(script.titles(), ["Passphrase", "Passphrase"], "{algorithm}");
	}
}

#[tokio::test]
async fn doesnt_ask_for_a_key_in_gpg_agent_that_the_server_refuses() {
	let (_home, socket, _) = GpgHome::new("ed25519");
	let script = Script::new(&[None]);
	let rules = Rules {
		key: Some(new_key().public_key().clone()),
		password: Some("right"),
		..Rules::default()
	};
	let rig = Rig::new(rules, Some(script.clone()), vec![], Some(socket)).await;

	rig.dial().await.unwrap_err();

	assert_eq!(script.titles(), ["Password"]);
}

#[tokio::test]
async fn a_cancelled_passphrase_of_a_key_in_gpg_agent_ends_the_login() {
	let (_home, socket, public) = GpgHome::new("ed25519");
	let script = Script::new(&[None]);
	let rules = Rules {
		key: Some(public),
		password: Some("right"),
		..Rules::default()
	};
	let rig = Rig::new(rules, Some(script.clone()), vec![], Some(socket)).await;

	let e = rig.dial().await.unwrap_err();

	assert!(format!("{e:#}").contains("cancelled"), "{e:#}");
	assert_eq!(script.titles(), ["Passphrase"]);
}

/// A gpg-agent with an Ed25519 key on a smart card, as gpg-agent 2.4 behaves.
struct CardAgent {
	key: PrivateKey,
	pin: &'static str,
	passes_scd: bool,
	state: Mutex<Card>,
}

struct Card {
	tries: u32,
	open: bool,
	data: Vec<u8>,
	requests: Vec<&'static str>,
}

const CARD_GRIP: &str = "0123456789ABCDEF0123456789ABCDEF01234567";
const NOT_IMPLEMENTED: &str = "ERR 67108933 Not implemented <GPG Agent>\n";
const BAD_PIN: &str = "ERR 100663383 Bad PIN <SCD>\n";

impl CardAgent {
	fn start(passes_scd: bool, tries: u32) -> (Arc<Self>, TempDir, PathBuf) {
		let dir = remowt_link_shared::socket::private_dir("remowt-test.").unwrap();
		let agent = Arc::new(Self {
			key: new_key(),
			pin: "123456",
			passes_scd,
			state: Mutex::new(Card {
				tries,
				open: false,
				data: Vec::new(),
				requests: Vec::new(),
			}),
		});
		let ssh_socket = dir.path().join("S.gpg-agent.ssh");
		let ssh = UnixListener::bind(&ssh_socket).unwrap();
		let main = UnixListener::bind(dir.path().join("S.gpg-agent")).unwrap();
		let served = agent.clone();
		tokio::spawn(async move {
			loop {
				tokio::select! {
					Ok((stream, _)) = ssh.accept() => tokio::spawn(served.clone().serve_ssh(stream)),
					Ok((stream, _)) = main.accept() => tokio::spawn(served.clone().serve(stream)),
				};
			}
		});
		(agent, dir, ssh_socket)
	}

	fn signature(&self, data: &[u8]) -> Vec<u8> {
		let signature: Signature = self.key.try_sign(data).unwrap();
		signature.as_bytes().to_vec()
	}

	fn requests(&self) -> Vec<&'static str> {
		std::mem::take(&mut self.state.lock().unwrap().requests)
	}

	async fn serve_ssh(self: Arc<Self>, mut stream: UnixStream) {
		let string = |bytes: &[u8]| [&(bytes.len() as u32).to_be_bytes()[..], bytes].concat();
		let public = self.key.public_key().public_key_bytes();
		while let Ok(length) = stream.read_u32().await {
			let mut request = vec![0; length as usize];
			stream.read_exact(&mut request).await.unwrap();
			let answer = if request[0] == 11 {
				[
					&[12, 0, 0, 0, 1],
					&string(&public)[..],
					&string(b"cardno:1"),
				]
				.concat()
			} else {
				self.state.lock().unwrap().requests.push("ssh");
				let rest = &request[1 + 4 + public.len()..];
				let length = u32::from_be_bytes(rest[..4].try_into().unwrap()) as usize;
				let signature = self.signature(&rest[4..4 + length]);
				let blob = [string(b"ssh-ed25519"), string(&signature)].concat();
				[&[14], &string(&blob)[..]].concat()
			};
			stream.write_all(&string(&answer)).await.unwrap();
		}
	}

	async fn serve(self: Arc<Self>, stream: UnixStream) {
		let (read, mut write) = stream.into_split();
		let mut lines = BufReader::new(read).lines();
		let fingerprint = self.key.public_key().fingerprint(HashAlg::Sha256);
		write.write_all(b"OK\n").await.unwrap();
		while let Ok(Some(line)) = lines.next_line().await {
			let (command, argument) = line.rsplit_once(' ').unwrap_or((&line, ""));
			let answer = match command {
				"KEYINFO --list" | "KEYINFO --ssh-list" => {
					let sort = if command.contains("ssh") { "S" } else { "-" };
					format!(
						"S KEYINFO {CARD_GRIP} T D27 OPENPGP.3 - - {fingerprint} - {sort}\nOK\n"
					)
				}
				"SETHASH" => {
					write.write_all(b"INQUIRE TBSDATA\n").await.unwrap();
					while lines.next_line().await.unwrap().unwrap() != "END" {}
					"OK\n".to_owned()
				}
				"PKSIGN" => NOT_IMPLEMENTED.to_owned(),
				_ if command.starts_with("SCD") && !self.passes_scd => {
					"ERR 67109139 Forbidden <GPG Agent>\n".to_owned()
				}
				"SCD GETATTR CHV-STATUS" => {
					let tries = self.state.lock().unwrap().tries;
					format!("S CHV-STATUS +0+127+127+127+{tries}+0+3\nOK\n")
				}
				"SCD SETDATA" | "SCD SETDATA --append" => {
					let mut card = self.state.lock().unwrap();
					if command == "SCD SETDATA" {
						card.data.clear();
					}
					let byte = |at| u8::from_str_radix(&argument[at..at + 2], 16).unwrap();
					card.data.extend((0..argument.len()).step_by(2).map(byte));
					"OK\n".to_owned()
				}
				"SCD PKAUTH" => {
					assert_eq!(argument, CARD_GRIP);
					self.state.lock().unwrap().requests.push("card");
					let open = self.state.lock().unwrap().open;
					let right = open || {
						write.write_all(b"INQUIRE PASSPHRASE\n").await.unwrap();
						let pin = lines.next_line().await.unwrap().unwrap();
						assert_eq!(lines.next_line().await.unwrap().unwrap(), "END");
						pin.strip_prefix("D ") == Some(self.pin)
					};
					let mut card = self.state.lock().unwrap();
					card.open = right;
					if right {
						let signature = self.signature(&card.data[15..]);
						let escaped: String =
							signature.iter().map(|b| format!("%{b:02X}")).collect();
						format!("D {escaped}\nOK\n")
					} else {
						card.tries -= 1;
						BAD_PIN.to_owned()
					}
				}
				_ => "OK\n".to_owned(),
			};
			write.write_all(answer.as_bytes()).await.unwrap();
		}
	}

	async fn rig(&self, script: &Script, socket: PathBuf) -> Rig {
		let rules = Rules {
			key: Some(self.key.public_key().clone()),
			..Rules::default()
		};
		Rig::new(rules, Some(script.clone()), vec![], Some(socket)).await
	}
}

#[tokio::test]
async fn asks_for_the_pin_of_an_ed25519_key_on_a_card_and_signs_once_per_login() {
	let (agent, _dir, socket) = CardAgent::start(true, 3);
	let script = Script::new(&[Some("wrong"), Some("123456")]);
	let rig = agent.rig(&script, socket).await;

	rig.dial().await.unwrap();
	assert_eq!(agent.requests(), ["card", "card"]);
	rig.dial().await.unwrap();
	assert_eq!(agent.requests(), ["card"]);

	assert_eq!(script.titles(), ["PIN", "PIN"]);
	let asked = script.asked.lock().unwrap();
	let tries: Vec<_> = asked
		.iter()
		.map(|(p, _)| p.details[2].value.as_str())
		.collect();
	assert_eq!(tries, ["3", "2"]);
}

#[tokio::test]
async fn a_wrong_pin_never_uses_up_the_last_try_of_the_card() {
	let (agent, _dir, socket) = CardAgent::start(true, 2);
	let script = Script::new(&[Some("wrong")]);
	let rig = agent.rig(&script, socket).await;

	rig.dial().await.unwrap_err();

	assert_eq!(agent.requests(), ["card"]);
	assert_eq!(agent.state.lock().unwrap().tries, 1);
}

#[tokio::test]
async fn a_card_that_gpg_agent_keeps_to_itself_signs_through_the_ssh_socket() {
	let (agent, _dir, socket) = CardAgent::start(false, 3);
	let script = Script::new(&[]);
	let rig = agent.rig(&script, socket).await;

	rig.dial().await.unwrap();

	assert_eq!(agent.requests(), ["ssh"]);
	assert!(script.titles().is_empty());
}
