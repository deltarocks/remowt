use std::sync::mpsc;
use std::time::Duration;

use zbus::{Connection, OwnedVariant, Proxy};

const LIMIT: Duration = Duration::from_millis(200);

async fn asked() -> zbus::Result<bool> {
	let connection = Connection::session().await?;
	let settings = Proxy::new(
		&connection,
		"org.freedesktop.portal.Desktop",
		"/org/freedesktop/portal/desktop",
		"org.freedesktop.portal.Settings",
	)
	.await?;
	let read = async |namespace: &str, key: &str| {
		settings
			.call::<_, _, OwnedVariant>("ReadOne", &(namespace, key))
			.await
	};
	let reduced = read("org.freedesktop.appearance", "reduced-motion")
		.await
		.is_ok_and(|value| u32::try_from(value).is_ok_and(|value| value == 1));
	let disabled = read("org.gnome.desktop.interface", "enable-animations")
		.await
		.is_ok_and(|value| bool::try_from(value).is_ok_and(|enabled| !enabled));
	Ok(reduced || disabled)
}

pub(crate) fn is_reduced() -> bool {
	let (answer, answered) = mpsc::channel();
	std::thread::spawn(move || {
		let _ = answer.send(zbus::block_on(asked()).unwrap_or(false));
	});
	answered.recv_timeout(LIMIT).unwrap_or(false)
}
