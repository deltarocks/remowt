use crate::Source;
pub use crate::generated::remowt::prompt::{Detail, Prompt};

impl Prompt {
	pub fn new(title: impl Into<String>) -> Self {
		Self {
			title: title.into(),
			message: String::new(),
			details: Vec::new(),
			source: Vec::new(),
			request: None,
		}
	}

	pub fn message(mut self, message: impl Into<String>) -> Self {
		self.message = message.into();
		self
	}

	pub fn detail(mut self, label: impl Into<String>, value: impl Into<String>) -> Self {
		self.details.push(Detail {
			label: label.into(),
			value: value.into(),
		});
		self
	}

	pub fn source(mut self, source: Source) -> Self {
		self.source.push(source);
		self
	}
}
