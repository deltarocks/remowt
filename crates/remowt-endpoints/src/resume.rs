/// Names a capability towards its holder, who presents it to get the capability back after the link
/// was lost.
pub(crate) struct ResumeId([u8; 16]);

impl ResumeId {
	pub(crate) fn new() -> Self {
		Self(rand::random())
	}

	pub(crate) fn bytes(&self) -> Option<Vec<u8>> {
		Some(self.0.to_vec())
	}
}
