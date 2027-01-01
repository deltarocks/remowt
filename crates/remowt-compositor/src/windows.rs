use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use remowt_link_shared::clipboard::Transfers;
use remowt_link_shared::window::{
	Configure, Cursor as WireCursor, DecorationMode, Decorations, Event, ICONS_SINCE, Icon,
	Image as WireImage, Lead, Locks, MAX_VIDEOS, Placed, PointerMode, Popup, Rect as WireRect,
	Role, SHARED_SINCE, Size as WireSize, Toplevel, Wish, WishFor,
};
use smithay::backend::allocator::Fourcc;
use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::renderer::element::Kind;
use smithay::backend::renderer::element::surface::{
	WaylandSurfaceRenderElement, render_elements_from_surface_tree,
};
use smithay::backend::renderer::utils::with_renderer_surface_state;
use smithay::backend::renderer::{Bind as _, Offscreen as _};
use smithay::desktop::utils::send_frames_surface_tree;
use smithay::desktop::{PopupKind, find_popup_root_surface};
use smithay::output::{Output, Scale as OutputScale};
use smithay::reexports::pixman::Image;
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State as Xdg;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{DisplayHandle, Resource as _};
use smithay::utils::{Logical, Physical, Point, Rectangle, Size, Transform};
use smithay::wayland::compositor::{
	TraversalAction, get_parent, send_surface_state, with_states, with_surface_tree_downward,
};
use smithay::wayland::fractional_scale::with_fractional_scale;
use smithay::wayland::shell::xdg::{
	PopupSurface, PositionerState, SurfaceCachedState, ToplevelSurface, XdgToplevelSurfaceData,
};
use tracing::{debug, error};

use crate::decorations::Asked;
use crate::icons::{Finder, Found, Wanted};
use crate::link::{Drawing, Joined, LinkId, ToLink, VideoPart};
use crate::motion::{Motion, Plan};
use crate::renderer::CpuRenderer;
use crate::rfb::{Cursor, Rect};
use crate::state::State;
use crate::toplevel_icon::Own;

pub const MAX_SIDE: i32 = 16384;
const MAX_DAMAGE: usize = 24;
const UNSEEN: Duration = Duration::from_secs(1);

struct Drawn {
	framebuffer: Image<'static, 'static>,
	damage: OutputDamageTracker,
	pixels: Size<i32, Physical>,
	size: WireSize,
	fresh: bool,
}

impl Drawn {
	fn whole(&self) -> Rect {
		Rect::all((self.pixels.w as u16, self.pixels.h as u16))
	}
}

pub struct PopupView {
	pub surface: PopupSurface,
	grab: bool,
	pub repositioned: Option<u32>,
}

pub struct View {
	pub id: u32,
	pub surface: WlSurface,
	pub popup: Option<PopupView>,
	described: Option<Toplevel>,
	announced: bool,
	wishes: Vec<Wish>,
	dirty: bool,
	drawn: Option<Drawn>,
	pub leader: Option<LinkId>,
	scale: f64,
	unseen_since: Instant,
	pub decorations: DecorationMode,
	pub asked: Asked,
	pub told: Option<Decorations>,
	icon: ViewIcon,
}

#[derive(Default)]
struct ViewIcon {
	committed: Arc<Own>,
	pending: Option<Arc<Own>>,
	wanted: Option<Arc<Wanted>>,
	settled: bool,
	found: Option<Option<WireImage>>,
}

impl View {
	fn icon_event(&self) -> Option<Event> {
		let image = self.icon.found.clone()?;
		Some(Event::Icon(Icon { id: self.id, image }))
	}

	pub fn is_announced(&self) -> bool {
		self.announced
	}

	fn forget(&mut self) {
		self.told = None;
		self.described = None;
		self.announced = false;
		self.drawn = None;
		self.dirty = true;
	}
}

#[derive(Default)]
pub struct Shown {
	pub motion: Motion,
	damage: Vec<Rect>,
	pub configure: Option<Configure>,
	visible: bool,
}

impl Shown {
	fn show(&mut self, visible: bool, drawn: Option<&Drawn>) {
		if self.visible == visible {
			return;
		}
		self.visible = visible;
		self.motion = Motion::default();
		self.damage.clear();
		if visible {
			self.damage.extend(drawn.map(Drawn::whole));
		}
	}

	fn has_room(&self) -> bool {
		self.visible && self.motion.has_room()
	}

	fn waits(&self) -> bool {
		!self.damage.is_empty() || self.motion.has_inexact() || self.motion.has_committed()
	}

	fn damaged(&mut self, rects: &[Rect]) {
		if !self.visible {
			return;
		}
		self.damage.extend(rects);
		if self.damage.len() > MAX_DAMAGE {
			let all = self.damage.drain(..).reduce(Rect::union);
			self.damage.extend(all);
		}
	}
}

pub struct Link {
	pub id: LinkId,
	pub to: Sender<ToLink>,
	pub version: u16,
	pub role: Role,
	/// Whether the viewer decodes the videos made here.
	pub video: bool,
	pub scale: Option<f64>,
	pub keymap: Option<String>,
	pub locks: Option<Locks>,
	pub focus: Option<u32>,
	pub at: Option<(u32, Point<f64, Logical>)>,
	pub clipboard: Vec<String>,
	pub clipboard_changed: bool,
	pub transfers: Transfers,
	pub keys: BTreeSet<u32>,
	pub buttons: BTreeSet<u32>,
	pub captured: bool,
	pub shown: HashMap<u32, Shown>,
	pub shows: Option<HashSet<u32>>,
}

impl Link {
	fn new(id: LinkId, joined: Joined) -> Self {
		Self {
			id,
			to: joined.to,
			version: joined.version,
			role: joined.role,
			video: false,
			scale: None,
			keymap: None,
			locks: None,
			focus: None,
			at: None,
			clipboard: Vec::new(),
			clipboard_changed: false,
			transfers: Transfers::default(),
			keys: BTreeSet::new(),
			buttons: BTreeSet::new(),
			captured: false,
			shown: HashMap::new(),
			shows: joined.shows.map(HashSet::from_iter),
		}
	}

	pub fn shows(&self, toplevel: u32) -> bool {
		let listed = |shows: &HashSet<u32>| shows.contains(&toplevel);
		self.shows.as_ref().is_none_or(listed)
	}

	pub fn leads(&self, toplevel: u32) -> bool {
		self.role == Role::Lead && self.shows(toplevel)
	}

	pub fn event(&self, event: Event) {
		let since = match event {
			Event::Leads(_)
			| Event::PopupPlaced(_)
			| Event::PointerMode(_)
			| Event::Decorations(_) => SHARED_SINCE,
			Event::Icon(_) => ICONS_SINCE,
			_ => 0,
		};
		if self.version >= since {
			let _ = self.to.send(ToLink::Event(event));
		}
	}

	fn update(&mut self, view: &View) {
		let Some(drawn) = &view.drawn else {
			return;
		};
		let videos = self.shown.values().filter(|s| s.motion.is_video()).count();
		let Some(shown) = self.shown.get_mut(&view.id) else {
			return;
		};
		if !shown.has_room() || !shown.waits() {
			return;
		}
		let video = self.video && (shown.motion.is_video() || videos < MAX_VIDEOS);
		let limit = (drawn.pixels.w as u16, drawn.pixels.h as u16);
		let mut plan = Plan::default();
		if !shown.damage.is_empty() || shown.motion.has_committed() {
			let damage = std::mem::take(&mut shown.damage);
			plan = shown.motion.drew(Instant::now(), damage, limit, video);
		}
		plan.exact.extend(shown.motion.sharpen());
		if plan != Plan::default() {
			let drawing = drawing(view.id, drawn, plan, &mut shown.motion);
			let _ = self.to.send(ToLink::Draw(drawing));
		}
	}
}

fn drawing(id: u32, drawn: &Drawn, plan: Plan, motion: &mut Motion) -> Drawing {
	let stride = drawn.framebuffer.stride() / 4;
	let (width, height) = (drawn.pixels.w as u32, drawn.pixels.h as u32);
	// SAFETY: the image owns `stride * height` pixels, and nothing draws to it here.
	let contents =
		unsafe { std::slice::from_raw_parts(drawn.framebuffer.data(), stride * height as usize) };
	motion.sent(Instant::now(), plan.video.is_some(), &plan.exact);
	Drawing {
		id,
		size: drawn.size.clone(),
		pixels: WireSize { width, height },
		video: match plan.video {
			Some(video) => VideoPart::Encode {
				content: video.rect.copy(contents, stride),
				video,
			},
			None if motion.is_video() => VideoPart::Unchanged,
			None => VideoPart::None,
		},
		patches: plan
			.exact
			.into_iter()
			.map(|rect| (rect, rect.copy(contents, stride)))
			.collect(),
		feedback: motion.feedback.clone(),
	}
}

pub struct Windows {
	pub links: Vec<Link>,
	next: u32,
	pub views: Vec<View>,
	scale: f64,
	pub typing: Option<LinkId>,
	pub pointing: Option<LinkId>,
	pub pointed_at: Instant,
	pub pointer_mode: Option<(LinkId, u32, PointerMode)>,
	pub keymap: Option<String>,
	pub decorations: DecorationMode,
	icons: Finder,
}

impl Windows {
	pub fn new(icons: Finder) -> Self {
		Self {
			links: Vec::new(),
			next: 1,
			views: Vec::new(),
			scale: 1.0,
			typing: None,
			pointing: None,
			pointed_at: Instant::now(),
			pointer_mode: None,
			keymap: None,
			decorations: DecorationMode::None,
			icons,
		}
	}

	pub fn link(&self, id: LinkId) -> Option<&Link> {
		self.links.iter().find(|link| link.id == id)
	}

	pub fn link_mut(&mut self, id: LinkId) -> Option<&mut Link> {
		self.links.iter_mut().find(|link| link.id == id)
	}

	pub fn watched(&self) -> bool {
		!self.links.is_empty()
	}

	fn is_ready(&self, view: &View) -> bool {
		view.announced
			&& self.links.iter().any(|link| {
				link.shown
					.get(&view.id)
					.is_some_and(|shown| shown.has_room() && (view.dirty || shown.waits()))
			})
	}

	pub fn has_ready(&self) -> bool {
		self.views.iter().any(|view| self.is_ready(view))
	}

	/// When a video has stood still for long enough, if nothing changes until then.
	pub fn settles_at(&self) -> Option<Instant> {
		let quiet = self.views.iter().filter(|v| v.announced && !v.dirty);
		quiet
			.flat_map(|view| {
				self.links
					.iter()
					.filter_map(|link| link.shown.get(&view.id))
					.filter(|shown| shown.has_room() && !shown.waits())
					.filter_map(|shown| shown.motion.settles_at())
			})
			.min()
	}

	fn is_visible(&self, view: &View) -> bool {
		let mut shown = self
			.links
			.iter()
			.filter_map(|link| link.shown.get(&view.id));
		shown.any(|shown| shown.visible)
	}

	pub fn next_unseen(&self) -> Option<Instant> {
		let unseen = self.views.iter().filter(|view| !self.is_visible(view));
		unseen.map(|view| view.unseen_since + UNSEEN).min()
	}

	pub fn event(&self, event: Event) {
		for link in &self.links {
			link.event(event.clone());
		}
	}

	pub fn cursor(&self, cursor: &Cursor) {
		self.event(cursor_event(cursor));
	}

	pub fn view(&self, id: u32) -> Option<&View> {
		self.views.iter().find(|v| v.id == id)
	}

	pub fn view_mut(&mut self, id: u32) -> Option<&mut View> {
		self.views.iter_mut().find(|v| v.id == id)
	}

	pub fn view_of(&self, surface: &WlSurface) -> Option<&View> {
		self.views.iter().find(|v| v.surface == *surface)
	}

	pub fn id(&self, surface: &WlSurface) -> Option<u32> {
		self.view_of(surface).filter(|v| v.announced).map(|v| v.id)
	}

	pub fn toplevel_of(&self, surface: &WlSurface) -> Option<&View> {
		let mut root = surface.clone();
		while let Some(parent) = get_parent(&root) {
			root = parent;
		}
		let view = self.view_of(&root)?;
		match &view.popup {
			Some(popup) => {
				let kind = PopupKind::Xdg(popup.surface.clone());
				self.view_of(&find_popup_root_surface(&kind).ok()?)
			}
			None => Some(view),
		}
	}

	pub fn leader(&self, id: u32) -> Option<LinkId> {
		self.toplevel_of(&self.view(id)?.surface)?.leader
	}

	fn candidate(&self, window: u32) -> Option<LinkId> {
		let leads = |id: &LinkId| self.link(*id).is_some_and(|l| l.leads(window));
		let newest = self.links.iter().rev().map(|link| link.id).find(leads);
		self.typing
			.filter(leads)
			.or(self.pointing.filter(leads))
			.or(newest)
	}

	pub fn scale_of(&self, surface: &WlSurface) -> f64 {
		self.toplevel_of(surface).map_or(self.scale, |v| v.scale)
	}

	pub fn add(&mut self, surface: WlSurface, popup: Option<PopupSurface>) {
		let id = self.next;
		self.next += 1;
		let parent = popup.as_ref().and_then(PopupSurface::get_parent_surface);
		let scale = parent.map_or(self.scale, |parent| self.scale_of(&parent));
		prefer_scale(&surface, scale);
		self.views.push(View {
			id,
			surface,
			popup: popup.map(|surface| PopupView {
				surface,
				grab: false,
				repositioned: None,
			}),
			described: None,
			announced: false,
			wishes: Vec::new(),
			dirty: true,
			drawn: None,
			leader: None,
			scale,
			unseen_since: Instant::now(),
			decorations: self.decorations.clone(),
			asked: Asked::default(),
			told: None,
			icon: ViewIcon::default(),
		});
	}

	fn drop_view(&mut self, id: u32, announced: bool) {
		if announced {
			self.event(Event::Closed(id));
		}
		for link in &mut self.links {
			link.shown.remove(&id);
			link.focus.take_if(|focus| *focus == id);
			link.at.take_if(|(at, _)| *at == id);
		}
	}

	pub fn remove(&mut self, surface: &WlSurface) {
		let Some(at) = self.views.iter().position(|v| v.surface == *surface) else {
			return;
		};
		let view = self.views.remove(at);
		self.drop_view(view.id, view.announced);
	}

	pub fn grabbed(&mut self, surface: &WlSurface) {
		let view = self.views.iter_mut().find(|v| v.surface == *surface);
		if let Some(popup) = view.and_then(|v| v.popup.as_mut()) {
			popup.grab = true;
		}
	}

	pub fn wish(&mut self, surface: &WlSurface, wish: Wish) {
		let Some(view) = self.views.iter_mut().find(|v| v.surface == *surface) else {
			return;
		};
		view.wishes.retain(|old| *old != wish);
		view.wishes.push(wish);
		let id = view.id;
		self.tell_wishes(id);
	}

	fn tell_wishes(&mut self, id: u32) {
		let Some(leader) = self.leader(id) else {
			return;
		};
		let Some(view) = self.view_mut(id).filter(|v| v.announced) else {
			return;
		};
		let wishes = std::mem::take(&mut view.wishes);
		if let Some(link) = self.link(leader) {
			for wish in wishes {
				link.event(Event::Wish(WishFor { id, wish }));
			}
		}
	}

	pub fn dragged(&self, surface: &WlSurface, event: impl FnOnce(u32) -> Event) {
		let Some(id) = self.id(surface) else {
			return;
		};
		let leader = self.leader(id).filter(|id| Some(*id) == self.pointing);
		if let Some(link) = leader.and_then(|id| self.link(id)) {
			link.event(event(id));
		}
	}

	pub fn repositioned(&mut self, surface: &PopupSurface, token: u32) -> bool {
		let Some(id) = self.id(surface.wl_surface()) else {
			return false;
		};
		let led = self.leader(id).is_some();
		let Some(popup) = self.view_mut(id).and_then(|v| v.popup.as_mut()) else {
			return false;
		};
		popup.repositioned = led.then_some(token);
		let grab = popup.grab;
		let Some(popup) = self.describe_popup(id, surface, grab) else {
			return false;
		};
		self.event(Event::PopupMoved(popup));
		if !led {
			surface.send_repositioned(token);
			self.tell_place(id);
		}
		true
	}

	pub fn tell_place(&self, id: u32) {
		let leader = self.leader(id);
		if let Some(event) = self.view(id).and_then(placed) {
			for link in self.links.iter().filter(|link| Some(link.id) != leader) {
				link.event(event.clone());
			}
		}
	}

	fn describe_popup(&self, id: u32, surface: &PopupSurface, grab: bool) -> Option<Popup> {
		let parent = self.id(&surface.get_parent_surface()?)?;
		let PositionerState {
			rect_size,
			anchor_rect,
			anchor_edges,
			gravity,
			constraint_adjustment,
			offset,
			..
		} = surface.with_pending_state(|state| state.positioner);
		Some(Popup {
			id,
			parent,
			grab,
			size: wire_size(rect_size),
			anchor_rect: WireRect {
				x: anchor_rect.loc.x,
				y: anchor_rect.loc.y,
				width: anchor_rect.size.w.max(0) as u32,
				height: anchor_rect.size.h.max(0) as u32,
			},
			anchor: anchor_edges as u32 as u8,
			gravity: gravity as u32 as u8,
			adjustment: constraint_adjustment.bits() as u8,
			offset_x: offset.x,
			offset_y: offset.y,
		})
	}

	fn describe_toplevel(&self, id: u32, toplevel: &ToplevelSurface) -> Toplevel {
		let parent = toplevel.parent().and_then(|parent| self.id(&parent));
		with_states(toplevel.wl_surface(), |states| {
			let (title, app_id) = states
				.data_map
				.get::<XdgToplevelSurfaceData>()
				.map(|data| {
					let data = data.lock().expect("not poisoned");
					(data.title.clone(), data.app_id.clone())
				})
				.unwrap_or_default();
			let mut cached = states.cached_state.get::<SurfaceCachedState>();
			let limits = cached.current();
			Toplevel {
				id,
				parent,
				title: title.unwrap_or_default(),
				app_id: app_id.unwrap_or_default(),
				min: wire_size(limits.min_size),
				max: wire_size(limits.max_size),
			}
		})
	}

	fn describe(&mut self, toplevel: &ToplevelSurface) -> Option<u32> {
		let id = self.view_of(toplevel.wl_surface())?.id;
		let described = self.describe_toplevel(id, toplevel);
		let view = self.view_mut(id)?;
		if view.described.as_ref() == Some(&described) {
			return None;
		}
		let new = !view.announced;
		view.described = Some(described.clone());
		view.announced = true;
		for link in &mut self.links {
			let visible = link.shows(id);
			link.shown.entry(id).or_default().show(visible, None);
			link.event(Event::Toplevel(described.clone()));
		}
		if let Some(event) = self.view(id).filter(|_| new).and_then(View::icon_event) {
			self.event(event);
		}
		new.then_some(id)
	}

	pub fn set_icon(&mut self, surface: &WlSurface, own: Arc<Own>) {
		if let Some(view) = self.views.iter_mut().find(|v| v.surface == *surface) {
			view.icon.pending = Some(own);
		}
	}

	fn commit_icon(&mut self, surface: &WlSurface) {
		if let Some(view) = self.views.iter_mut().find(|v| v.surface == *surface)
			&& let Some(own) = view.icon.pending.take()
		{
			view.icon.committed = own;
		}
	}

	pub fn find_icon(&mut self, surface: &WlSurface, display: &DisplayHandle) {
		let Some(at) = self.views.iter().position(|v| v.surface == *surface) else {
			return;
		};
		let view = &mut self.views[at];
		let Some(app_id) = view.described.as_ref().map(|d| d.app_id.clone()) else {
			return;
		};
		let client = surface.client();
		let wanted = Wanted {
			pid: client
				.as_ref()
				.and_then(|client| client.get_credentials(display).ok())
				.map(|credentials| credentials.pid),
			client: client.map(|client| client.id()),
			app_id,
			own: view.icon.committed.clone(),
		};
		if view.icon.wanted.as_deref() == Some(&wanted) {
			return;
		}
		let wanted = Arc::new(wanted);
		view.icon.wanted = Some(wanted.clone());
		view.icon.settled = false;
		let window = view.id;
		let known = self.views.iter().find_map(|other| {
			let same = other.icon.settled && other.icon.wanted.as_ref() == Some(&wanted);
			other.icon.found.clone().filter(|_| same)
		});
		match known {
			Some(image) => self.found_icon(Found {
				window,
				wanted,
				image,
			}),
			None => {
				let _ = self.icons.send((window, wanted));
			}
		}
	}

	pub fn found_icon(&mut self, found: Found) {
		let Some(view) = self.view_mut(found.window) else {
			return;
		};
		if view.icon.wanted.as_ref() != Some(&found.wanted) {
			return;
		}
		view.icon.settled = true;
		if view.icon.found.as_ref() == Some(&found.image) {
			return;
		}
		view.icon.found = Some(found.image);
		if let Some(event) = view.icon_event().filter(|_| view.announced) {
			self.event(event);
		}
	}

	fn popup_committed(&mut self, surface: &WlSurface) -> bool {
		let Some(view) = self.view_of(surface) else {
			return false;
		};
		let Some(popup) = &view.popup else {
			return false;
		};
		let (id, grab, popup) = (view.id, popup.grab, popup.surface.clone());
		if !view.announced
			&& let Some(description) = self.describe_popup(id, &popup, grab)
		{
			if let Some(view) = self.view_mut(id) {
				view.announced = true;
			}
			let toplevel = self.toplevel_of(surface).map(|view| view.id);
			for link in &mut self.links {
				let visible = toplevel.is_some_and(|id| link.shows(id));
				link.shown.entry(id).or_default().show(visible, None);
				link.event(Event::Popup(description.clone()));
			}
		}
		if !popup.is_initial_configure_sent() && self.leader(id).is_none() {
			self.place_alone(id);
		}
		popup.is_initial_configure_sent()
	}

	fn place_alone(&mut self, id: u32) {
		let Some(popup) = self.view_mut(id).and_then(|v| v.popup.as_mut()) else {
			return;
		};
		if let Some(token) = popup.repositioned.take() {
			popup.surface.send_repositioned(token);
		} else if popup.surface.is_initial_configure_sent() {
			return;
		} else if let Err(e) = popup.surface.send_configure() {
			debug!("configuring a popup failed: {e}");
		}
		self.tell_place(id);
	}

	fn introduce(&mut self, to: LinkId) {
		let mut events = Vec::new();
		let mut told = HashSet::new();
		let mut rest: Vec<&Toplevel> = self
			.views
			.iter()
			.filter(|v| v.announced)
			.filter_map(|v| v.described.as_ref())
			.collect();
		let ids: HashSet<u32> = rest.iter().map(|toplevel| toplevel.id).collect();
		while !rest.is_empty() {
			let waits = |toplevel: &&Toplevel| {
				let parent = toplevel.parent;
				parent.is_some_and(|id| ids.contains(&id) && !told.contains(&id))
			};
			let (later, now): (Vec<_>, Vec<_>) = rest.iter().copied().partition(waits);
			let stuck = now.is_empty();
			let now = if stuck { later.clone() } else { now };
			told.extend(now.iter().map(|toplevel| toplevel.id));
			events.extend(now.into_iter().cloned().map(Event::Toplevel));
			rest = if stuck { Vec::new() } else { later };
		}
		for view in self.views.iter().filter(|v| v.announced) {
			events.extend(view.told.clone().map(Event::Decorations));
			events.extend(view.icon_event());
			if let Some(popup) = &view.popup
				&& let Some(described) = self.describe_popup(view.id, &popup.surface, popup.grab)
			{
				events.push(Event::Popup(described));
				events.extend(placed(view));
			}
		}
		let Some(link) = self.link(to) else {
			return;
		};
		let mut shown = HashMap::new();
		for view in self.views.iter().filter(|v| v.announced) {
			let toplevel = self.toplevel_of(&view.surface).map(|view| view.id);
			let visible = toplevel.is_some_and(|id| link.shows(id));
			let entry: &mut Shown = shown.entry(view.id).or_default();
			entry.show(visible, view.drawn.as_ref());
		}
		if let Some(link) = self.link_mut(to) {
			link.shown = shown;
			for event in events {
				link.event(event);
			}
		}
	}
}

fn cursor_event(cursor: &Cursor) -> Event {
	Event::Cursor(WireCursor {
		width: cursor.width,
		height: cursor.height,
		hotspot_x: cursor.hotspot.0,
		hotspot_y: cursor.hotspot.1,
		data: cursor
			.pixels
			.iter()
			.flat_map(|p| p.to_le_bytes())
			.collect::<Vec<u8>>(),
	})
}

fn placed(view: &View) -> Option<Event> {
	let popup = view.popup.as_ref().map(|popup| &popup.surface)?;
	if !popup.is_initial_configure_sent() {
		return None;
	}
	let geometry = popup.with_pending_state(|state| state.geometry);
	let WireSize { width, height } = wire_size(geometry.size);
	Some(Event::PopupPlaced(Placed {
		id: view.id,
		rect: WireRect {
			x: geometry.loc.x,
			y: geometry.loc.y,
			width,
			height,
		},
	}))
}

fn wire_size(size: Size<i32, Logical>) -> WireSize {
	WireSize {
		width: size.w.max(0) as u32,
		height: size.h.max(0) as u32,
	}
}

fn whole_scale(scale: f64) -> i32 {
	scale.ceil().max(1.0) as i32
}

pub fn prefer_scale(surface: &WlSurface, scale: f64) {
	with_surface_tree_downward(
		surface,
		(),
		|_, _, ()| TraversalAction::DoChildren(()),
		|surface, states, ()| {
			send_surface_state(surface, states, whole_scale(scale), Transform::Normal);
			with_fractional_scale(states, |fractional| fractional.set_preferred_scale(scale));
		},
		|_, _, ()| true,
	);
}

impl State {
	pub fn link_joined(&mut self, id: LinkId, joined: Joined) {
		let cursor = cursor_event(&self.cursor);
		let Some(windows) = &mut self.windows else {
			return;
		};
		let link = Link::new(id, joined);
		link.event(cursor);
		windows.links.push(link);
		windows.introduce(id);
		self.elect();
	}

	pub fn link_left(&mut self, id: LinkId) {
		if let Some(link) = self.windows.as_mut().and_then(|w| w.link_mut(id)) {
			link.role = Role::Watch;
		}
		self.stop_input(id);
		let Some(windows) = &mut self.windows else {
			return;
		};
		windows.links.retain(|link| link.id != id);
		if !windows.watched() {
			for view in &mut windows.views {
				view.drawn = None;
				view.dirty = true;
			}
		}
		let led: Vec<u32> = windows
			.views
			.iter()
			.filter(|v| v.leader == Some(id))
			.map(|v| v.id)
			.collect();
		for window in led {
			self.pass_lead(window);
		}
	}

	fn pass_lead(&mut self, window: u32) {
		let next = self.windows.as_ref().and_then(|w| w.candidate(window));
		self.set_leader(window, next);
	}

	pub fn change_role(&mut self, id: LinkId, role: Role) {
		let Some(link) = self.windows.as_mut().and_then(|w| w.link_mut(id)) else {
			return;
		};
		link.role = role;
		if link.role == Role::Watch {
			self.stop_input(id);
		}
		self.review_leads(id);
		self.elect();
		self.hand_keyboard();
	}

	pub fn show_only(&mut self, id: LinkId, shows: Vec<u32>) {
		let Some(windows) = &mut self.windows else {
			return;
		};
		let toplevels: HashMap<u32, u32> = windows
			.views
			.iter()
			.filter_map(|view| Some((view.id, windows.toplevel_of(&view.surface)?.id)))
			.collect();
		let Some(link) = windows.links.iter_mut().find(|link| link.id == id) else {
			return;
		};
		link.shows = Some(shows.into_iter().collect());
		for view in &windows.views {
			let visible = toplevels.get(&view.id).is_some_and(|id| link.shows(*id));
			if let Some(shown) = link.shown.get_mut(&view.id) {
				shown.show(visible, view.drawn.as_ref());
			}
		}
		self.review_leads(id);
		self.elect();
	}

	fn review_leads(&mut self, id: LinkId) {
		let Some(windows) = &self.windows else {
			return;
		};
		let Some(link) = windows.link(id) else {
			return;
		};
		let lost: Vec<u32> = windows
			.views
			.iter()
			.filter(|v| v.leader == Some(id) && !link.leads(v.id))
			.map(|v| v.id)
			.collect();
		for window in lost {
			self.pass_lead(window);
		}
	}

	fn elect(&mut self) {
		let Some(windows) = &self.windows else {
			return;
		};
		let without: Vec<u32> = windows
			.views
			.iter()
			.filter(|v| v.announced && v.popup.is_none() && v.leader.is_none())
			.map(|v| v.id)
			.collect();
		for id in without {
			self.pass_lead(id);
		}
	}

	pub fn set_leader(&mut self, id: u32, leader: Option<LinkId>) {
		let Some(windows) = &mut self.windows else {
			return;
		};
		let Some(view) = windows.view_mut(id) else {
			return;
		};
		let before = std::mem::replace(&mut view.leader, leader);
		if before != leader {
			for (link, leads) in [(before, false), (leader, true)] {
				if let Some(link) = link.and_then(|id| windows.link(id)) {
					link.event(Event::Leads(Lead { id, leads }));
				}
			}
			if before.is_some() {
				for popup in windows.popups_of(id) {
					windows.place_alone(popup);
				}
			}
			windows.tell_wishes(id);
		}
		match leader.and_then(|id| windows.link(id)) {
			Some(link) => {
				let scale = link.scale;
				let configure = link.shown.get(&id).and_then(|s| s.configure.clone());
				if let Some(scale) = scale {
					self.rescale(id, scale);
				}
				if let Some(configure) = configure {
					self.apply_configure(&configure);
				}
			}
			None => self.size_alone(id),
		}
	}

	fn size_alone(&self, id: u32) {
		if let Some(toplevel) = self.toplevel(id)
			&& !toplevel.is_initial_configure_sent()
		{
			toplevel.with_pending_state(|state| state.states.set(Xdg::Activated));
			self.set_fullscreen(&toplevel, false);
			toplevel.send_configure();
		}
	}

	pub fn describe(&mut self, toplevel: &ToplevelSurface) {
		let Some(windows) = &mut self.windows else {
			return;
		};
		let Some(new) = windows.describe(toplevel) else {
			return;
		};
		windows.tell_decorations(new);
		let parent = toplevel.parent().and_then(|p| windows.view_of(&p)?.leader);
		let leads = |id: &LinkId| windows.link(*id).is_some_and(|l| l.leads(new));
		let leader = parent.filter(leads).or(windows.candidate(new));
		self.set_leader(new, leader);
	}

	pub fn window_committed(&mut self, surface: &WlSurface) {
		let toplevel = self
			.window(surface)
			.and_then(|window| window.toplevel().cloned());
		if let Some(toplevel) = toplevel {
			self.describe(&toplevel);
			if let Some(windows) = &mut self.windows {
				windows.commit_icon(surface);
				windows.find_icon(surface, &self.display);
			}
			if !toplevel.is_initial_configure_sent() {
				return;
			}
		} else if !self
			.windows
			.as_mut()
			.is_some_and(|windows| windows.popup_committed(surface))
		{
			return;
		}
		let Some(windows) = &mut self.windows else {
			return;
		};
		if let Some(view) = windows.views.iter_mut().find(|v| v.surface == *surface) {
			view.dirty = true;
			for link in &mut windows.links {
				if let Some(shown) = link.shown.get_mut(&view.id) {
					shown.motion.committed(Instant::now());
				}
			}
		}
	}

	pub fn draw_windows(&mut self) {
		let Some(mut windows) = self.windows.take() else {
			return;
		};
		let mut views = std::mem::take(&mut windows.views);
		let time = self.time();
		let watched = windows.watched();
		for view in &mut views {
			for link in &mut windows.links {
				if let Some(shown) = link.shown.get_mut(&view.id) {
					shown.motion.settle(Instant::now());
				}
			}
			if windows.is_ready(view) {
				if std::mem::take(&mut view.dirty) {
					self.draw_view(&mut windows, view);
				}
				for link in &mut windows.links {
					link.update(view);
				}
			} else if watched && (windows.is_visible(view) || view.unseen_since.elapsed() < UNSEEN)
			{
				continue;
			}
			view.unseen_since = Instant::now();
			send_frames(&view.surface, &self.output, time);
		}
		windows.views = views;
		self.windows = Some(windows);
	}

	fn draw_view(&mut self, windows: &mut Windows, view: &mut View) {
		let mapped = with_renderer_surface_state(&view.surface, |s| s.buffer().is_some());
		if mapped != Some(true) {
			if view.drawn.is_some() {
				windows.drop_view(view.id, true);
				view.forget();
				view.leader = None;
				view.dirty = false;
			}
			return;
		}
		let geometry = match &view.popup {
			Some(popup) => PopupKind::Xdg(popup.surface.clone()).geometry(),
			None => match self.window(&view.surface) {
				Some(window) => window.geometry(),
				None => return,
			},
		};
		let pixels: Size<i32, Physical> = geometry
			.size
			.to_f64()
			.to_physical(view.scale)
			.to_i32_round();
		if !(1..=MAX_SIDE).contains(&pixels.w) || !(1..=MAX_SIDE).contains(&pixels.h) {
			return;
		}
		if view
			.drawn
			.as_ref()
			.is_none_or(|drawn| drawn.pixels != pixels)
		{
			let framebuffer = match self
				.renderer
				.create_buffer(Fourcc::Argb8888, (pixels.w, pixels.h).into())
			{
				Ok(framebuffer) => framebuffer,
				Err(e) => {
					error!("allocating a window failed: {e}");
					return;
				}
			};
			for link in &mut windows.links {
				if let Some(shown) = link.shown.get_mut(&view.id) {
					shown.motion.resized();
					shown.damage.clear();
				}
			}
			view.drawn = Some(Drawn {
				framebuffer,
				damage: OutputDamageTracker::new(pixels, view.scale, Transform::Normal),
				pixels,
				size: wire_size(geometry.size),
				fresh: true,
			});
		}
		let Some(drawn) = &mut view.drawn else {
			return;
		};
		let at: Point<i32, Physical> = geometry.loc.to_f64().to_physical(view.scale).to_i32_round();
		let elements: Vec<WaylandSurfaceRenderElement<CpuRenderer>> =
			render_elements_from_surface_tree(
				&mut self.renderer,
				&view.surface,
				(-at.x, -at.y),
				view.scale,
				1.0,
				Kind::Unspecified,
			);
		let mut target = match self.renderer.bind(&mut drawn.framebuffer) {
			Ok(target) => target,
			Err(e) => {
				error!("binding a window failed: {e}");
				return;
			}
		};
		let age = usize::from(!drawn.fresh);
		let changed: Vec<Rectangle<i32, Physical>> = match drawn.damage.render_output(
			&mut self.renderer,
			&mut target,
			age,
			&elements,
			[0.0; 4],
		) {
			Ok(result) => result.damage.cloned().unwrap_or_default(),
			Err(e) => {
				error!("drawing a window failed: {e}");
				return;
			}
		};
		drop(target);

		let limit = (pixels.w as u16, pixels.h as u16);
		let mut rects: Vec<Rect> = changed
			.iter()
			.filter_map(|r| Rect::clipped((r.loc.x, r.loc.y), (r.size.w, r.size.h), limit))
			.collect();
		if drawn.fresh {
			rects = vec![Rect::all(limit)];
			drawn.fresh = false;
		}
		drawn.size = wire_size(geometry.size);
		for link in &mut windows.links {
			if let Some(shown) = link.shown.get_mut(&view.id) {
				shown.damaged(&rects);
			}
		}
	}

	pub fn toplevel(&self, id: u32) -> Option<ToplevelSurface> {
		let surface = self.windows.as_ref()?.view(id)?.surface.clone();
		self.window(&surface)?.toplevel().cloned()
	}

	pub fn configure(&mut self, from: LinkId, configure: Configure) {
		let Some(windows) = &mut self.windows else {
			return;
		};
		let leads = windows.leader(configure.id) == Some(from);
		let link = windows.link_mut(from);
		if let Some(shown) = link.and_then(|link| link.shown.get_mut(&configure.id)) {
			shown.configure = Some(configure.clone());
		}
		if leads {
			self.apply_configure(&configure);
		}
	}

	fn apply_configure(&self, configure: &Configure) {
		let Some(toplevel) = self.toplevel(configure.id) else {
			return;
		};
		let size = |side: u32| side.min(MAX_SIDE as u32) as i32;
		toplevel.with_pending_state(|state| {
			let known = configure.size.width != 0 && configure.size.height != 0;
			state.size = known.then(|| {
				let WireSize { width, height } = configure.size;
				(size(width), size(height)).into()
			});
			for (on, name) in [
				(configure.activated, Xdg::Activated),
				(configure.maximized, Xdg::Maximized),
				(configure.resizing, Xdg::Resizing),
			] {
				if on {
					state.states.set(name);
				} else {
					state.states.unset(name);
				}
			}
		});
		self.set_fullscreen(&toplevel, configure.fullscreen);
		if toplevel.is_initial_configure_sent() {
			toplevel.send_pending_configure();
		} else {
			toplevel.send_configure();
		}
	}

	pub fn rescale(&mut self, id: u32, scale: f64) {
		let Some(windows) = &mut self.windows else {
			return;
		};
		windows.scale = scale;
		let mut changed = windows.popups_of(id);
		changed.push(id);
		for id in changed {
			let Some(view) = windows.view_mut(id).filter(|v| v.scale != scale) else {
				continue;
			};
			view.scale = scale;
			view.drawn = None;
			view.dirty = true;
			prefer_scale(&view.surface, scale);
		}
		if self.output.current_scale().fractional_scale() != scale {
			self.output.change_current_state(
				None,
				None,
				Some(OutputScale::Fractional(scale)),
				None,
			);
		}
	}
}

impl Windows {
	pub fn drawn_size(&self, id: u32) -> Option<Size<f64, Logical>> {
		let WireSize { width, height } = self.view(id)?.drawn.as_ref()?.size;
		Some((f64::from(width.max(1)), f64::from(height.max(1))).into())
	}

	fn popups_of(&self, id: u32) -> Vec<u32> {
		self.views
			.iter()
			.filter(|v| v.popup.is_some())
			.filter(|v| self.toplevel_of(&v.surface).is_some_and(|t| t.id == id))
			.map(|v| v.id)
			.collect()
	}
}

fn send_frames(surface: &WlSurface, output: &Output, time: u32) {
	let time = Duration::from_millis(time.into());
	send_frames_surface_tree(surface, output, time, Some(Duration::ZERO), |_, _| {
		Some(output.clone())
	});
}
