use std::str::FromStr;

use bifrostlink::Config;
use camino::Utf8PathBuf;

use crate::generated::remowt::fs::Error;
use crate::generated::remowt::fs::service::Client;

impl<C: Config> Client<C> {
	pub async fn read_file_text(&self, path: impl Into<Utf8PathBuf>) -> Result<String, Error> {
		let v = self
			.read_file_tiny(path.into())
			.await
			.map_err(|_| Error::Unknown)?;
		let v = v?;
		String::from_utf8(v).map_err(|_| Error::InvalidUtf8)
	}
	pub async fn read_file_value<T: FromStr>(
		&self,
		path: impl Into<Utf8PathBuf>,
	) -> Result<Result<T, T::Err>, Error> {
		let text = self.read_file_text(path).await?;
		Ok(T::from_str(&text))
	}
	pub async fn mktemp_dir(&self) -> Result<Utf8PathBuf, Error> {
		self.mktemp_dir_raw().await.map_err(|_| Error::Unknown)?
	}
	pub async fn read_dir(&self, path: impl Into<Utf8PathBuf>) -> Result<Vec<Utf8PathBuf>, Error> {
		self.read_dir_raw(path.into())
			.await
			.map_err(|_| Error::Unknown)?
	}
}
