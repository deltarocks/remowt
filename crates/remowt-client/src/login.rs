use std::borrow::Cow;
use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context as _, Result, bail};
use futures::future::BoxFuture;
use remowt_ui_prompt::{Error as PromptError, Prompt, Prompter, Result as PromptResult, Source};
use russh::client::{AuthResult, Handle, KeyboardInteractiveAuthResponse};
use russh::keys::agent::AgentIdentity;
use russh::keys::agent::client::AgentClient;
use russh::keys::{
	Error as KeyError, HashAlg, PrivateKey, PrivateKeyWithHashAlg, PublicKey, load_public_key,
	load_secret_key,
};
use russh::{MethodKind, MethodSet, SendError, Signer};
use tokio::net::UnixStream;
use tokio::sync::Mutex;
use tokio::task::spawn_blocking;
use tracing::{debug, warn};

use crate::SshHandler;
use crate::gpg::ssh::{GpgAgent, LockedKey, Signed};

const ATTEMPTS: usize = 3;
const DEFAULT_KEYS: [&str; 3] = ["id_ed25519", "id_ecdsa", "id_rsa"];

pub(crate) trait Asker: Send + Sync {
	fn ask<'a>(&'a self, prompt: &'a Prompt, echo: bool) -> BoxFuture<'a, PromptResult<String>>;
	fn confirm<'a>(&'a self, prompt: &'a Prompt) -> BoxFuture<'a, PromptResult<bool>>;
}

impl<P: Prompter> Asker for P {
	fn ask<'a>(&'a self, prompt: &'a Prompt, echo: bool) -> BoxFuture<'a, PromptResult<String>> {
		Box::pin(self.prompt_text(prompt, echo))
	}

	fn confirm<'a>(&'a self, prompt: &'a Prompt) -> BoxFuture<'a, PromptResult<bool>> {
		Box::pin(self.prompt_radio(prompt))
	}
}

/// The keys that the user unlocked. Its lock is held while asking, so hosts that take the same key
/// ask for its passphrase once.
#[derive(Default)]
pub(crate) struct Unlocked(Mutex<HashMap<PathBuf, Arc<PrivateKey>>>);

pub(crate) struct Login {
	user: String,
	host: String,
	identities: Vec<PathBuf>,
	agent: Option<PathBuf>,
	asker: Option<Arc<dyn Asker>>,
	unlocked: Arc<Unlocked>,
	password: Mutex<Option<String>>,
	answered: AtomicBool,
	strict: bool,
}

struct Accepted;
impl From<SendError> for ProbeError {
	fn from(_: SendError) -> Self {
		Self::Closed
	}
}
enum ProbeError {
	Accepted,
	Closed,
}
impl Signer for Accepted {
	type Error = ProbeError;

	async fn auth_sign(
		&mut self,
		_: &AgentIdentity,
		_: Option<HashAlg>,
		_: Vec<u8>,
	) -> Result<Vec<u8>, ProbeError> {
		Err(ProbeError::Accepted)
	}
}

struct Tried {
	result: AuthResult,
	questions: usize,
}

struct AgentSigner<'a> {
	login: &'a Login,
	agent: &'a mut AgentClient<UnixStream>,
	locked: Option<(&'a mut GpgAgent, LockedKey, String)>,
}

enum SignError {
	Agent(KeyError),
	Cancelled(anyhow::Error),
	Closed,
}
impl From<SendError> for SignError {
	fn from(_: SendError) -> Self {
		Self::Closed
	}
}

impl Signer for AgentSigner<'_> {
	type Error = SignError;

	async fn auth_sign(
		&mut self,
		identity: &AgentIdentity,
		rsa_hash: Option<HashAlg>,
		mut data: Vec<u8>,
	) -> Result<Vec<u8>, SignError> {
		if let Some((gpg, key, name)) = &mut self.locked {
			let public = identity.public_key();
			match self
				.login
				.sign_locked(gpg, key, name, &public, rsa_hash, &data)
				.await
			{
				Ok(Some(signature)) => {
					let length = u32::try_from(signature.len()).expect("a short signature");
					data.extend_from_slice(&length.to_be_bytes());
					data.extend(signature);
					return Ok(data);
				}
				Ok(None) => return Err(SignError::Agent(KeyError::AgentFailure)),
				Err(e) if is_cancelled(&e) => return Err(SignError::Cancelled(e)),
				Err(e) => debug!("leaving {name} to the ssh socket of gpg-agent: {e:#}"),
			}
		}
		self.agent
			.sign_request(identity, rsa_hash, data)
			.await
			.map_err(SignError::Agent)
	}
}

fn is_cancelled(e: &anyhow::Error) -> bool {
	matches!(e.downcast_ref(), Some(PromptError::Cancelled(_)))
}

enum KeyFile {
	Open(Arc<PrivateKey>),
	Locked(Option<PublicKey>),
}

fn read_key(path: &Path) -> Result<KeyFile, KeyError> {
	match load_secret_key(path, None) {
		Ok(key) => Ok(KeyFile::Open(Arc::new(key))),
		Err(KeyError::KeyIsEncrypted) => {
			let own = fs::read_to_string(path)
				.ok()
				.and_then(|text| PrivateKey::from_openssh(text).ok())
				.map(|key| key.public_key().clone());
			let mut beside = path.as_os_str().to_owned();
			beside.push(".pub");
			Ok(KeyFile::Locked(
				own.or_else(|| load_public_key(beside).ok()),
			))
		}
		Err(e) => Err(e),
	}
}

fn home() -> Option<PathBuf> {
	env::var_os("HOME").map(PathBuf::from)
}

fn in_home(path: PathBuf) -> PathBuf {
	match (path.strip_prefix("~"), home()) {
		(Ok(rest), Some(home)) => home.join(rest),
		_ => path,
	}
}

impl Login {
	pub(crate) fn new(
		user: String,
		host: String,
		identity: Option<PathBuf>,
		configured: Option<Vec<PathBuf>>,
		strict: bool,
		asker: Option<Arc<dyn Asker>>,
		unlocked: Arc<Unlocked>,
	) -> Self {
		let agent = env::var_os("SSH_AUTH_SOCK")
			.filter(|_| identity.is_none())
			.map(PathBuf::from);
		let identities = match (identity, configured) {
			(Some(identity), _) => vec![identity],
			(None, Some(configured)) => configured.into_iter().map(in_home).collect(),
			(None, None) => home()
				.map(|home| DEFAULT_KEYS.map(|name| home.join(".ssh").join(name)).into())
				.unwrap_or_default(),
		};
		Self {
			user,
			host,
			identities,
			agent,
			asker,
			unlocked,
			password: Mutex::default(),
			answered: AtomicBool::new(false),
			strict,
		}
	}

	pub(crate) fn has_answers(&self) -> bool {
		self.answered.load(Ordering::Relaxed)
	}

	pub(crate) async fn accept_host(&self, host: &str, port: u16, key: &PublicKey) -> Result<()> {
		let unknown = || format!("the host key of {host} is not in known_hosts");
		let Some(asker) = self.asker.as_ref().filter(|_| !self.strict) else {
			bail!(unknown());
		};
		let prompt = Prompt::new("Unknown host key")
			.message("Connect to this host, and trust this key from now on?")
			.detail("Host", format!("{host}, port {port}"))
			.detail("Key", key.algorithm().to_string())
			.detail("Fingerprint", key.fingerprint(HashAlg::Sha256).to_string())
			.source(Source(Cow::Owned(format!("ssh login: {}", self.host))));
		if !asker.confirm(&prompt).await.with_context(unknown)? {
			bail!("{}, and was refused", unknown());
		}
		Ok(())
	}

	pub(crate) async fn log_in(&self, sess: &mut Handle<SshHandler>) -> Result<()> {
		let rsa_hash = sess.best_supported_rsa_hash().await?.flatten();
		let mut offered = Vec::new();
		let mut methods = match sess.authenticate_none(self.user.clone()).await? {
			AuthResult::Success => return Ok(()),
			AuthResult::Failure {
				remaining_methods, ..
			} => remaining_methods,
		};

		if let Some(socket) = &self.agent
			&& methods.contains(&MethodKind::PublicKey)
		{
			match self
				.with_agent(sess, rsa_hash, socket, &mut offered)
				.await?
			{
				Some(AuthResult::Success) => return Ok(()),
				Some(AuthResult::Failure {
					remaining_methods, ..
				}) => methods = remaining_methods,
				None => {}
			}
		}
		for path in &self.identities {
			if !methods.contains(&MethodKind::PublicKey) {
				break;
			}
			match self.with_key(sess, rsa_hash, path, &offered).await? {
				Some(AuthResult::Success) => return Ok(()),
				Some(AuthResult::Failure {
					remaining_methods, ..
				}) => methods = remaining_methods,
				None => {}
			}
		}
		if self.asker.is_some() && self.with_password(sess, methods).await? {
			return Ok(());
		}
		bail!("ssh authentication as {} failed", self.user)
	}

	async fn with_agent(
		&self,
		sess: &mut Handle<SshHandler>,
		rsa_hash: Option<HashAlg>,
		socket: &Path,
		offered: &mut Vec<PublicKey>,
	) -> Result<Option<AuthResult>> {
		let mut agent = match AgentClient::connect_uds(socket).await {
			Ok(agent) => agent,
			Err(e) => {
				debug!("no ssh agent: {e}");
				return Ok(None);
			}
		};
		let identities = match agent.request_identities().await {
			Ok(identities) => identities,
			Err(e) => {
				warn!("the ssh agent doesn't list its keys: {e}");
				return Ok(None);
			}
		};
		let mut gpg = match self.asker.is_some() {
			true => self.gpg_agent(socket).await.unwrap_or_else(|e| {
				warn!(
					"{} asks for the passphrases of its keys itself: {e:#}",
					socket.display()
				);
				None
			}),
			false => None,
		};
		let mut last = None;
		for identity in identities {
			let AgentIdentity::PublicKey { key, comment } = identity else {
				continue;
			};
			let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();
			let locked = gpg.as_mut().and_then(|(gpg, keys)| {
				let name = match comment.as_str() {
					"" | "(none)" => fingerprint.clone(),
					comment => format!("{comment} ({fingerprint})"),
				};
				Some((gpg, keys.remove(&fingerprint)?, name))
			});
			offered.push(key.clone());
			let tried = sess
				.authenticate_publickey_with(
					self.user.clone(),
					key,
					rsa_hash,
					&mut AgentSigner {
						login: self,
						agent: &mut agent,
						locked,
					},
				)
				.await;
			match tried {
				Ok(result) if result.success() => return Ok(Some(result)),
				Ok(result) => last = Some(result),
				Err(SignError::Cancelled(e)) => return Err(e),
				Err(SignError::Closed) => bail!("{} closed the connection", self.host),
				Err(SignError::Agent(e)) => {
					warn!(
						"the ssh agent didn't sign with a key that {} takes: {e}",
						self.host
					);
				}
			}
		}
		Ok(last)
	}

	async fn gpg_agent(
		&self,
		socket: &Path,
	) -> Result<Option<(GpgAgent, HashMap<String, LockedKey>)>> {
		let Some(mut gpg) = GpgAgent::behind(socket).await? else {
			return Ok(None);
		};
		let keys = gpg.locked_keys().await?;
		Ok(Some((gpg, keys)))
	}

	async fn with_key(
		&self,
		sess: &mut Handle<SshHandler>,
		rsa_hash: Option<HashAlg>,
		path: &Path,
		offered: &[PublicKey],
	) -> Result<Option<AuthResult>> {
		let known = self.unlocked.0.lock().await.get(path).cloned();
		let key = match known {
			Some(key) => key,
			None => match read_key(path) {
				Ok(KeyFile::Open(key)) => key,
				Ok(KeyFile::Locked(_)) if self.asker.is_none() => {
					warn!("the ssh key {} is locked", path.display());
					return Ok(None);
				}
				Ok(KeyFile::Locked(public)) => {
					if let Some(public) = public {
						if offered.iter().any(|o| o.key_data() == public.key_data()) {
							return Ok(None);
						}
						let probed = sess
							.authenticate_publickey_with(
								self.user.clone(),
								public,
								rsa_hash,
								&mut Accepted,
							)
							.await;
						match probed {
							Ok(result) => return Ok(Some(result)),
							Err(ProbeError::Accepted) => {}
							Err(ProbeError::Closed) => bail!("{} closed the connection", self.host),
						}
					}
					let Some(key) = self.unlock(path).await? else {
						return Ok(None);
					};
					key
				}
				Err(KeyError::IO(e)) if e.kind() == std::io::ErrorKind::NotFound => {
					return Ok(None);
				}
				Err(e) => {
					warn!("can't read the ssh key {}: {e}", path.display());
					return Ok(None);
				}
			},
		};
		if offered
			.iter()
			.any(|o| o.key_data() == key.public_key().key_data())
		{
			return Ok(None);
		}
		let result = sess
			.authenticate_publickey(self.user.clone(), PrivateKeyWithHashAlg::new(key, rsa_hash))
			.await?;
		Ok(Some(result))
	}

	async fn sign_locked(
		&self,
		gpg: &mut GpgAgent,
		key: &LockedKey,
		name: &str,
		public: &PublicKey,
		rsa_hash: Option<HashAlg>,
		data: &[u8],
	) -> Result<Option<Vec<u8>>> {
		let _one_at_a_time = self.unlocked.0.lock().await;
		let (title, locked, wrong) = if key.on_card {
			(
				"PIN",
				"The ssh key is on a smart card.",
				"That PIN is wrong. The card locks itself after a few wrong ones.",
			)
		} else {
			(
				"Passphrase",
				"The ssh key in gpg-agent is locked.",
				"That passphrase doesn't open the ssh key.",
			)
		};
		for attempt in 0..ATTEMPTS {
			let mut prompt = self
				.prompt(title)
				.message(if attempt == 0 { locked } else { wrong })
				.detail("Key", name);
			if key.on_card {
				let tries = gpg.pin_tries(key).await?;
				if attempt > 0 && tries.is_none_or(|tries| tries <= 1) {
					break;
				}
				if let Some(tries) = tries {
					prompt = prompt.detail("Tries left", tries.to_string());
				}
			}
			let ask = || self.ask(&prompt, false);
			match gpg.sign(key, public, rsa_hash, data, ask).await? {
				Signed::Signature(signature) => {
					self.answered.store(true, Ordering::Relaxed);
					return Ok(Some(signature));
				}
				Signed::WrongPassphrase => {}
			}
		}
		Ok(None)
	}

	async fn unlock(&self, path: &Path) -> Result<Option<Arc<PrivateKey>>> {
		let mut unlocked = self.unlocked.0.lock().await;
		if let Some(key) = unlocked.get(path) {
			return Ok(Some(key.clone()));
		}
		for attempt in 0..ATTEMPTS {
			let prompt = self
				.prompt("Passphrase")
				.message(if attempt == 0 {
					"The ssh key is locked."
				} else {
					"That passphrase doesn't open the ssh key."
				})
				.detail("Key", path.display().to_string());
			let passphrase = self.ask(&prompt, false).await?;
			let file = path.to_owned();
			let opened = spawn_blocking(move || load_secret_key(file, Some(&passphrase))).await?;
			match opened {
				Ok(key) => {
					let key = Arc::new(key);
					unlocked.insert(path.to_owned(), key.clone());
					self.answered.store(true, Ordering::Relaxed);
					return Ok(Some(key));
				}
				Err(e) => debug!("the passphrase of {} is wrong: {e}", path.display()),
			}
		}
		Ok(None)
	}

	async fn with_password(
		&self,
		sess: &mut Handle<SshHandler>,
		mut methods: MethodSet,
	) -> Result<bool> {
		let mut known = self.password.lock().await.clone();
		let mut refused = 0;
		while refused < ATTEMPTS && !sess.is_closed() {
			let again = refused > 0;
			let interactive = methods.contains(&MethodKind::KeyboardInteractive);
			let tried = if interactive {
				self.interactively(sess, known.take(), again).await?
			} else if methods.contains(&MethodKind::Password) {
				let password = match known.take() {
					Some(password) => password,
					None => self.ask(&self.password_prompt(again), false).await?,
				};
				self.remember(&password).await;
				let result = sess
					.authenticate_password(self.user.clone(), password.clone())
					.await?;
				Tried {
					result,
					questions: 1,
				}
			} else {
				return Ok(false);
			};
			match tried.result {
				AuthResult::Success => return Ok(true),
				AuthResult::Failure {
					remaining_methods,
					partial_success,
				} => {
					*self.password.lock().await = None;
					methods = remaining_methods;
					if partial_success {
						refused = 0;
					} else if tried.questions == 0 {
						methods.remove(MethodKind::KeyboardInteractive);
					} else {
						refused += 1;
					}
				}
			}
		}
		Ok(false)
	}

	async fn interactively(
		&self,
		sess: &mut Handle<SshHandler>,
		mut known: Option<String>,
		again: bool,
	) -> Result<Tried> {
		let mut questions = 0;
		let mut response = sess
			.authenticate_keyboard_interactive_start(self.user.clone(), None)
			.await?;
		loop {
			let (name, instructions, prompts) = match response {
				KeyboardInteractiveAuthResponse::Success => {
					return Ok(Tried {
						result: AuthResult::Success,
						questions,
					});
				}
				KeyboardInteractiveAuthResponse::Failure {
					remaining_methods,
					partial_success,
				} => {
					return Ok(Tried {
						result: AuthResult::Failure {
							remaining_methods,
							partial_success,
						},
						questions,
					});
				}
				KeyboardInteractiveAuthResponse::InfoRequest {
					name,
					instructions,
					prompts,
				} => (name, instructions, prompts),
			};
			let mut answers = Vec::new();
			for asked in prompts {
				questions += 1;
				let known = known.take().filter(|_| !asked.echo);
				let answer = match known {
					Some(known) => known,
					None => {
						let mut prompt = self.password_prompt(again);
						let what = asked.prompt.trim().trim_end_matches(':');
						if !what.is_empty() {
							what.clone_into(&mut prompt.title);
						}
						for said in [&name, &instructions] {
							if !said.trim().is_empty() {
								prompt.message.push('\n');
								prompt.message.push_str(said.trim());
							}
						}
						self.ask(&prompt, asked.echo).await?
					}
				};
				if !asked.echo && questions == 1 {
					self.remember(&answer).await;
				}
				answers.push(answer);
			}
			response = sess
				.authenticate_keyboard_interactive_respond(answers)
				.await?;
		}
	}

	async fn remember(&self, password: &str) {
		*self.password.lock().await = Some(password.to_owned());
		self.answered.store(true, Ordering::Relaxed);
	}

	fn password_prompt(&self, again: bool) -> Prompt {
		self.prompt("Password").message(if again {
			"That wasn't accepted. The host asks again."
		} else {
			"The host asks for a login."
		})
	}

	fn prompt(&self, title: &str) -> Prompt {
		Prompt::new(title)
			.detail("User", self.user.clone())
			.source(Source(Cow::Owned(format!("ssh login: {}", self.host))))
	}

	async fn ask(&self, prompt: &Prompt, echo: bool) -> Result<String> {
		let asker = self.asker.as_ref().context("nobody can be asked")?;
		asker
			.ask(prompt, echo)
			.await
			.with_context(|| format!("{} asks for a {}", self.host, prompt.title.to_lowercase()))
	}
}

#[cfg(test)]
#[path = "login_tests.rs"]
mod tests;
