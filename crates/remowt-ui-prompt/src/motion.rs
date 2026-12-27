use std::sync::mpsc;
use std::time::Duration;

use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::OwnedValue;

const LIMIT: Duration = Duration::from_millis(200);

fn asked() -> zbus::Result<bool> {
	let connection = Connection::session()?;
	let settings = Proxy::new(
		&connection,
		"org.freedesktop.portal.Desktop",
		"/org/freedesktop/portal/desktop",
		"org.freedesktop.portal.Settings",
	)?;
	let read = |namespace: &str, key: &str| {
		settings.call::<_, _, OwnedValue>("ReadOne", &(namespace, key))
	};
	let reduced = read("org.freedesktop.appearance", "reduced-motion")
		.is_ok_and(|value| u32::try_from(value).is_ok_and(|value| value == 1));
	let disabled = read("org.gnome.desktop.interface", "enable-animations")
		.is_ok_and(|value| bool::try_from(value).is_ok_and(|enabled| !enabled));
	Ok(reduced || disabled)
}

pub(crate) fn is_reduced() -> bool {
	let (answer, answered) = mpsc::channel();
	std::thread::spawn(move || {
		let _ = answer.send(asked().unwrap_or(false));
	});
	answered.recv_timeout(LIMIT).unwrap_or(false)
}
