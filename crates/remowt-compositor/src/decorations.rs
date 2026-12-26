use std::sync::atomic::Ordering;

use remowt_link_shared::window::{DecorationMode, Decorations, Event};
use smithay::reexports::wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode;
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State as Xdg;
use smithay::reexports::wayland_protocols_misc::server_decoration::server::org_kde_kwin_server_decoration::{
	Mode as KdeMode, OrgKdeKwinServerDecoration,
};
use smithay::reexports::wayland_server::WEnum;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::wayland::shell::kde::decoration::{KdeDecorationHandler, KdeDecorationState};
use smithay::wayland::shell::xdg::ToplevelSurface;
use smithay::wayland::shell::xdg::decoration::XdgDecorationHandler;

use crate::state::State;
use crate::windows::{View, Windows};

#[derive(Default, PartialEq, Eq)]
pub enum Asked {
	#[default]
	Nothing,
	Follows,
	Said {
		own: bool,
	},
}

impl View {
	fn may_draw_own(&self) -> bool {
		!matches!(self.asked, Asked::Follows | Asked::Said { own: false })
	}

	pub fn hides_own(&self) -> bool {
		self.decorations == DecorationMode::Hidden && self.may_draw_own()
	}

	pub fn decorated(&self) -> Decorations {
		let own = match (&self.asked, &self.decorations) {
			(Asked::Follows, mode) => *mode == DecorationMode::Own,
			_ => self.may_draw_own() && !self.hides_own(),
		};
		Decorations {
			id: self.id,
			mode: self.decorations.clone(),
			own,
		}
	}
}

impl Windows {
	pub fn tell_decorations(&mut self, id: u32) {
		let Some(view) = self.view_mut(id).filter(|v| v.is_announced()) else {
			return;
		};
		let decorated = view.decorated();
		if view.told.as_ref() != Some(&decorated) {
			view.told = Some(decorated.clone());
			self.event(Event::Decorations(decorated));
		}
	}
}

impl State {
	pub fn decorate(&mut self, id: Option<u32>, mode: &DecorationMode) {
		let Some(windows) = &mut self.windows else {
			return;
		};
		if id.is_none() {
			windows.decorations = mode.clone();
			let offered = *mode != DecorationMode::Own;
			self.decorated_here.store(offered, Ordering::Relaxed);
		}
		let mut changed = Vec::new();
		for view in &mut windows.views {
			if view.popup.is_none() && id.is_none_or(|id| id == view.id) {
				view.decorations = mode.clone();
				changed.push(view.id);
			}
		}
		for id in changed {
			self.redecorate(id);
		}
	}

	fn redecorate(&mut self, id: u32) {
		let Some(toplevel) = self.toplevel(id) else {
			return;
		};
		self.set_decoration_mode(&toplevel);
		let configured = self.windows.as_ref().and_then(|windows| {
			let shown = windows.link(windows.leader(id)?)?.shown.get(&id)?;
			Some(shown.configure.as_ref()?.fullscreen)
		});
		self.set_fullscreen(&toplevel, configured.unwrap_or(false));
		if toplevel.is_initial_configure_sent() {
			toplevel.send_pending_configure();
		}
		if let Some(windows) = &mut self.windows {
			windows.tell_decorations(id);
		}
	}

	pub fn set_fullscreen(&self, toplevel: &ToplevelSurface, wanted: bool) {
		let windows = self.windows.as_ref();
		let view = windows.and_then(|w| w.view_of(toplevel.wl_surface()));
		let fullscreen = wanted || view.is_some_and(View::hides_own);
		toplevel.with_pending_state(|state| {
			if fullscreen {
				state.states.set(Xdg::Fullscreen);
			} else {
				state.states.unset(Xdg::Fullscreen);
			}
		});
	}

	fn set_decoration_mode(&self, toplevel: &ToplevelSurface) {
		let windows = self.windows.as_ref();
		let view = windows.and_then(|w| w.view_of(toplevel.wl_surface()));
		let Some(view) = view else {
			toplevel.with_pending_state(|state| state.decoration_mode = Some(Mode::ServerSide));
			return;
		};
		if view.asked == Asked::Follows {
			let own = view.decorations == DecorationMode::Own;
			let mode = if own {
				Mode::ClientSide
			} else {
				Mode::ServerSide
			};
			toplevel.with_pending_state(|state| state.decoration_mode = Some(mode));
		}
	}

	fn asked(&mut self, surface: &WlSurface, asked: Asked) {
		let windows = self.windows.as_mut();
		let view = windows.and_then(|w| w.views.iter_mut().find(|v| v.surface == *surface));
		if let Some(view) = view
			&& view.asked != asked
		{
			view.asked = asked;
			let id = view.id;
			self.redecorate(id);
		}
	}
}

impl XdgDecorationHandler for State {
	fn new_decoration(&mut self, toplevel: ToplevelSurface) {
		self.asked(toplevel.wl_surface(), Asked::Follows);
		self.set_decoration_mode(&toplevel);
	}

	fn request_mode(&mut self, toplevel: ToplevelSurface, _: Mode) {
		self.unset_mode(toplevel);
	}

	fn unset_mode(&mut self, toplevel: ToplevelSurface) {
		self.set_decoration_mode(&toplevel);
		if toplevel.is_initial_configure_sent() {
			toplevel.send_configure();
		}
	}
}

impl KdeDecorationHandler for State {
	fn kde_decoration_state(&self) -> &KdeDecorationState {
		&self.kde_decorations
	}

	fn request_mode(
		&mut self,
		surface: &WlSurface,
		decoration: &OrgKdeKwinServerDecoration,
		mode: WEnum<KdeMode>,
	) {
		let WEnum::Value(mode) = mode else {
			return;
		};
		decoration.mode(mode);
		let own = mode == KdeMode::Client;
		let windows = self.windows.as_ref();
		let view = windows.and_then(|w| w.view_of(surface));
		if view.is_some_and(|view| view.asked != Asked::Follows) {
			self.asked(surface, Asked::Said { own });
		}
	}
}
