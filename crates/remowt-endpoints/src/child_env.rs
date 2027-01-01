use std::pin::Pin;
use std::sync::Arc;

use crate::subprocess::EnvVar;

type Answer = Pin<Box<dyn Future<Output = Vec<EnvVar>> + Send>>;

#[derive(Clone, Default)]
pub struct ChildEnv(Option<Arc<dyn Fn() -> Answer + Send + Sync>>);

impl ChildEnv {
	pub fn new<F: Future<Output = Vec<EnvVar>> + Send + 'static>(
		env: impl Fn() -> F + Send + Sync + 'static,
	) -> Self {
		Self(Some(Arc::new(move || Box::pin(env()))))
	}

	pub(crate) async fn with(&self, own: Vec<EnvVar>) -> Vec<EnvVar> {
		let Some(env) = &self.0 else {
			return own;
		};
		let mut all = env().await;
		all.extend(own);
		all
	}
}
