//! Decides which part of a window is sent as video, at which rate, and when it is made exact again.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use crate::rfb::Rect;

const MAX_IN_FLIGHT: usize = 3;
/// An application that takes longer to draw again isn't moving.
const PAUSE: Duration = Duration::from_millis(300);
const HELD: Duration = Duration::from_millis(50);
const SLOW: Duration = Duration::from_millis(500);
const VERY_SLOW: Duration = Duration::from_secs(1);
const STREAK: usize = 5;
const LONG_STREAK: Duration = Duration::from_millis(500);
/// Frames that are smaller when they are sent exactly stay so.
const HEAVY: usize = 32 * 1024;
const TOO_MUCH: f64 = 100_000_000.0;
const MIN_SIDE: u16 = 64;
const BAND: usize = 256 * 1024;

const QUEUED: Duration = Duration::from_millis(80);
const UNQUEUED: Duration = Duration::from_millis(40);
const AFTER_LOWERING: Duration = Duration::from_millis(500);
const MIN_KBIT: u32 = 300;

/// What was learned while sending a window.
#[derive(Default)]
pub struct Feedback {
	pub packed: AtomicUsize,
	pub refused: AtomicBool,
}

struct Seen {
	at: Instant,
	area: Rect,
	held: bool,
}

struct Sent {
	at: Instant,
	pixels: usize,
	video: bool,
}

struct Region {
	rect: Rect,
	touched: Instant,
	heavy_outside: usize,
	rate: Rate,
}

struct Rate {
	kbit: u32,
	limits: (u32, u32),
	fastest: Option<Duration>,
	lowered: Option<Instant>,
}

impl Rate {
	fn new(pixels: usize, link: Option<u32>) -> Self {
		let pixels = u32::try_from(pixels / 1000).unwrap_or(u32::MAX);
		let max = pixels.saturating_mul(12).max(MIN_KBIT);
		let usual = pixels.saturating_mul(2).clamp(MIN_KBIT, max);
		let kbit = link.map_or(usual, |link| {
			(link / 5 * 3).clamp(MIN_KBIT, usual.saturating_mul(2).min(max))
		});
		Self {
			kbit,
			limits: (MIN_KBIT, max),
			fastest: None,
			lowered: None,
		}
	}

	/// A frame that took longer than the fastest one waited behind others.
	fn shown(&mut self, took: Duration, now: Instant) {
		let fastest = self.fastest.map_or(took, |fastest| fastest.min(took));
		self.fastest = Some(fastest + Duration::from_micros(125));
		let calm = self
			.lowered
			.is_none_or(|at| now.duration_since(at) >= AFTER_LOWERING);
		let (min, max) = self.limits;
		if took > fastest + QUEUED {
			if calm {
				self.kbit = (self.kbit / 10 * 7).max(min);
				self.lowered = Some(now);
			}
		} else if took <= fastest + UNQUEUED {
			self.kbit = (self.kbit + self.kbit / 50 + 1).min(max);
		}
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Video {
	pub rect: Rect,
	pub start: bool,
	pub kbit: u32,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Plan {
	pub video: Option<Video>,
	pub exact: Vec<Rect>,
}

#[derive(Default)]
pub struct Motion {
	committed: Option<Instant>,
	drawn: Option<Instant>,
	streak: VecDeque<Seen>,
	since: Option<Instant>,
	sent: VecDeque<Sent>,
	took: Option<Duration>,
	region: Option<Region>,
	/// What the viewer has only as video saw it last.
	inexact: Vec<Rect>,
	pub feedback: Arc<Feedback>,
}

fn covers(outer: Rect, inner: Rect) -> bool {
	outer.union(inner) == outer
}

fn overlap(a: Rect, b: Rect) -> bool {
	without(a, b) != [a]
}

/// The parts of `rect` that lie outside of `hole`.
fn without(rect: Rect, hole: Rect) -> Vec<Rect> {
	let (right, bottom) = (rect.x + rect.width, rect.y + rect.height);
	let left = hole.x.clamp(rect.x, right);
	let hole_right = (hole.x + hole.width).clamp(rect.x, right);
	let top = hole.y.clamp(rect.y, bottom);
	let hole_bottom = (hole.y + hole.height).clamp(rect.y, bottom);
	if left >= hole_right || top >= hole_bottom {
		return vec![rect];
	}
	let part = |x: u16, y: u16, right: u16, bottom: u16| Rect {
		x,
		y,
		width: right - x,
		height: bottom - y,
	};
	[
		part(rect.x, rect.y, right, top),
		part(rect.x, hole_bottom, right, bottom),
		part(rect.x, top, left, hole_bottom),
		part(hole_right, top, right, hole_bottom),
	]
	.into_iter()
	.filter(|part| part.width > 0 && part.height > 0)
	.collect()
}

fn pixels(rect: Rect) -> usize {
	usize::from(rect.width) * usize::from(rect.height)
}

/// Video has even sides.
fn encodable(area: Rect, window: (u16, u16)) -> Option<Rect> {
	let even = |start: u16, len: u16, limit: u16| {
		if len.is_multiple_of(2) {
			len
		} else if start + len < limit {
			len + 1
		} else {
			len - 1
		}
	};
	let rect = Rect {
		width: even(area.x, area.width, window.0),
		height: even(area.y, area.height, window.1),
		..area
	};
	(rect.width >= MIN_SIDE && rect.height >= MIN_SIDE).then_some(rect)
}

fn bands(rect: Rect) -> impl Iterator<Item = Rect> {
	let rows = (BAND / usize::from(rect.width)).clamp(1, usize::from(u16::MAX)) as u16;
	(0..rect.height).step_by(rows.into()).map(move |at| Rect {
		y: rect.y + at,
		height: rows.min(rect.height - at),
		..rect
	})
}

impl Motion {
	pub fn committed(&mut self, now: Instant) {
		self.committed.get_or_insert(now);
	}

	pub fn has_committed(&self) -> bool {
		self.committed.is_some()
	}

	/// Starts over, except for the frames that are on their way.
	pub fn resized(&mut self) {
		*self = Self {
			sent: std::mem::take(&mut self.sent),
			took: self.took,
			..Self::default()
		};
	}

	pub fn is_video(&self) -> bool {
		self.region.is_some()
	}

	/// Whether another frame may be on its way.
	pub fn has_room(&self) -> bool {
		self.sent.len() < self.room()
	}

	fn room(&self) -> usize {
		if self.region.is_some() {
			return MAX_IN_FLIGHT;
		}
		let slow = match self.took {
			Some(took) => took >= SLOW && self.packed() >= HEAVY,
			None => self.sent.iter().any(|sent| sent.pixels > BAND),
		};
		if slow { 1 } else { MAX_IN_FLIGHT }
	}

	fn packed(&self) -> usize {
		self.feedback.packed.load(Ordering::Relaxed)
	}

	fn refused(&self) -> bool {
		self.feedback.refused.load(Ordering::Relaxed)
	}

	/// Plans how to send what has changed.
	pub fn drew(
		&mut self,
		now: Instant,
		changed: Vec<Rect>,
		window: (u16, u16),
		video: bool,
	) -> Plan {
		let committed = self.committed.take();
		let follows = self
			.drawn
			.zip(committed)
			.is_some_and(|(drawn, committed)| committed.saturating_duration_since(drawn) <= PAUSE);
		self.drawn = Some(now);
		let Some(area) = changed.iter().copied().reduce(Rect::union) else {
			return Plan::default();
		};
		if !follows {
			self.streak.clear();
			self.since = None;
		}
		self.since.get_or_insert(now);
		if self.streak.len() == STREAK {
			self.streak.pop_front();
		}
		self.streak.push_back(Seen {
			at: now,
			area,
			held: committed.is_some_and(|at| now.duration_since(at) > HELD),
		});

		let video = video && !self.refused();
		if !video {
			self.end_video();
		}
		let start = match &mut self.region {
			Some(region) => {
				let outside = !covers(region.rect, area)
					&& self.feedback.packed.load(Ordering::Relaxed) >= HEAVY;
				region.heavy_outside = if outside { region.heavy_outside + 1 } else { 0 };
				region.heavy_outside >= STREAK
			}
			None => video && self.is_too_much(now),
		};
		let started = start && self.start_video(now, window);

		let mut plan = Plan {
			video: None,
			exact: changed,
		};
		if let Some(region) = &mut self.region {
			if started || plan.exact.iter().any(|rect| overlap(*rect, region.rect)) {
				region.touched = now;
				plan.video = Some(Video {
					rect: region.rect,
					start: started,
					kbit: region.rate.kbit,
				});
			}
			plan.exact = plan
				.exact
				.into_iter()
				.flat_map(|rect| without(rect, region.rect))
				.collect();
		}
		self.inexact
			.retain(|old| !plan.exact.iter().any(|new| covers(*new, *old)));
		plan
	}

	/// Whether the window moves all the time, and the link doesn't keep up or has to carry too much.
	fn is_too_much(&self, now: Instant) -> bool {
		let packed = self.packed();
		let Some(since) = self.since.filter(|_| packed >= HEAVY) else {
			return false;
		};
		if self.took.is_some_and(|took| took >= VERY_SLOW) && self.streak.len() >= 2 {
			return true;
		}
		if self.streak.len() < STREAK || now.duration_since(since) < LONG_STREAK {
			return false;
		}
		let held = self.streak.iter().filter(|seen| seen.held).count();
		let span = now.duration_since(self.streak[0].at).as_secs_f64();
		let rate = (packed * 8 * (STREAK - 1)) as f64 / span.max(0.001);
		held * 2 > STREAK || rate > TOO_MUCH
	}

	fn start_video(&mut self, now: Instant, window: (u16, u16)) -> bool {
		let moving = self.streak.iter().map(|seen| seen.area);
		let old = self.region.as_ref().map(|region| region.rect);
		let Some(area) = moving.chain(old).reduce(Rect::union) else {
			return false;
		};
		let Some(rect) = encodable(area, window) else {
			return false;
		};
		self.end_video();
		let link = self.took.map(|took| {
			let bits = self.packed().saturating_mul(8) as u128;
			u32::try_from(bits / took.as_millis().max(1)).unwrap_or(u32::MAX)
		});
		self.inexact = std::mem::take(&mut self.inexact)
			.into_iter()
			.flat_map(|old| without(old, rect))
			.collect();
		self.region = Some(Region {
			rect,
			touched: now,
			heavy_outside: 0,
			rate: Rate::new(pixels(rect), link),
		});
		true
	}

	/// Whatever was sent as video has to be sent exactly after this.
	pub fn end_video(&mut self) {
		if let Some(region) = self.region.take() {
			self.inexact.extend(bands(region.rect));
		}
	}

	/// Ends the video when nothing has moved for a while.
	pub fn settle(&mut self, now: Instant) {
		if self.committed.is_none() && self.settles_at().is_some_and(|at| at <= now) {
			self.end_video();
		}
	}

	pub fn settles_at(&self) -> Option<Instant> {
		self.region.as_ref().map(|region| region.touched + PAUSE)
	}

	pub fn has_inexact(&self) -> bool {
		!self.inexact.is_empty()
	}

	/// Takes a part that is to be sent exactly now.
	pub fn sharpen(&mut self) -> Option<Rect> {
		(!self.inexact.is_empty()).then(|| self.inexact.remove(0))
	}

	pub fn sent(&mut self, now: Instant, video: bool, exact: &[Rect]) {
		self.sent.push_back(Sent {
			at: now,
			pixels: exact.iter().copied().map(pixels).sum(),
			video,
		});
	}

	pub fn shown(&mut self, now: Instant) {
		let Some(sent) = self.sent.pop_front() else {
			return;
		};
		let took = now.duration_since(sent.at);
		match &mut self.region {
			Some(region) if sent.video => region.rate.shown(took, now),
			_ if !sent.video => self.took = Some(took),
			_ => {}
		}
	}
}

#[cfg(test)]
mod tests {
	use std::sync::atomic::Ordering;
	use std::time::{Duration, Instant};

	use super::{BAND, HEAVY, Motion, PAUSE, Plan, Rate, Rect, pixels, without};

	const WINDOW: (u16, u16) = (1001, 700);
	const FRAME: Duration = Duration::from_millis(16);

	fn rect(x: u16, y: u16, width: u16, height: u16) -> Rect {
		Rect {
			x,
			y,
			width,
			height,
		}
	}

	struct Link {
		motion: Motion,
		now: Instant,
		packed: usize,
		takes: Duration,
	}

	impl Link {
		fn new(packed: usize, takes: Duration) -> Self {
			Self {
				motion: Motion::default(),
				now: Instant::now(),
				packed,
				takes,
			}
		}

		/// The application draws as soon as it may, and the link shows one frame after another.
		fn frame(&mut self, changed: Rect) -> Plan {
			self.motion.committed(self.now);
			let mut showing = self.now;
			while !self.motion.has_room() {
				showing += self.takes;
				self.motion.shown(showing);
			}
			self.now = showing + FRAME;
			let plan = self.motion.drew(self.now, vec![changed], WINDOW, true);
			self.motion
				.sent(self.now, plan.video.is_some(), &plan.exact);
			if plan.video.is_none() {
				let feedback = &self.motion.feedback;
				feedback.packed.store(self.packed, Ordering::Relaxed);
			}
			if self.takes <= FRAME {
				self.motion.shown(self.now + self.takes);
			}
			plan
		}

		fn frames_until_video(&mut self, changed: Rect, limit: usize) -> Option<usize> {
			(0..limit).find(|_| self.frame(changed).video.is_some())
		}
	}

	#[test]
	fn a_fast_link_stays_exact() {
		let mut link = Link::new(HEAVY * 4, FRAME);
		assert_eq!(link.frames_until_video(rect(0, 0, 640, 480), 500), None);
	}

	#[test]
	fn too_much_for_any_link_becomes_video() {
		let mut link = Link::new(1 << 20, FRAME);
		let started = link.frames_until_video(rect(0, 0, 640, 480), 100);
		assert!(started.is_some_and(|at| at > 20), "{started:?}");
	}

	#[test]
	fn a_slow_link_gets_video() {
		let mut link = Link::new(1 << 18, Duration::from_millis(400));
		let started = link.frames_until_video(rect(0, 0, 640, 480), 100);
		assert!(started.is_some_and(|at| at < 10), "{started:?}");
		let mut link = Link::new(1 << 22, Duration::from_secs(6));
		let started = link.frames_until_video(rect(0, 0, 640, 480), 100);
		assert!(started.is_some_and(|at| at <= 2), "{started:?}");
	}

	#[test]
	fn small_changes_stay_exact_on_a_slow_link() {
		let mut link = Link::new(HEAVY / 2, Duration::from_millis(400));
		assert_eq!(link.frames_until_video(rect(0, 0, 640, 480), 100), None);
	}

	#[test]
	fn a_window_that_pauses_stays_exact() {
		let mut link = Link::new(1 << 20, Duration::from_millis(400));
		for _ in 0..50 {
			assert!(link.frame(rect(0, 0, 640, 480)).video.is_none());
			link.now += link.takes * 3 + PAUSE * 2;
			while !link.motion.sent.is_empty() {
				link.motion.shown(link.now);
			}
			link.motion.took = Some(link.takes);
		}
	}

	#[test]
	fn a_refused_window_stays_exact() {
		let mut link = Link::new(1 << 20, Duration::from_millis(400));
		link.motion.feedback.refused.store(true, Ordering::Relaxed);
		assert_eq!(link.frames_until_video(rect(0, 0, 640, 480), 50), None);
	}

	#[test]
	fn what_lies_outside_of_the_video_is_sent_exactly() {
		let mut link = Link::new(1 << 20, Duration::from_millis(400));
		let moving = rect(100, 100, 901, 301);
		link.frames_until_video(moving, 50).expect("video");
		let video = link.frame(moving).video.expect("video goes on");
		assert_eq!(video.rect, rect(100, 100, 900, 302));
		assert!(!video.start);
		let plan = link.frame(moving);
		assert_eq!(plan.exact, [rect(1000, 100, 1, 301)]);
		let plan = link.frame(rect(0, 0, 50, 50));
		assert_eq!((plan.video, plan.exact), (None, vec![rect(0, 0, 50, 50)]));
	}

	#[test]
	fn a_video_that_ends_is_made_exact_once() {
		let mut link = Link::new(1 << 20, Duration::from_millis(400));
		let moving = rect(0, 0, 1000, 700);
		link.frames_until_video(moving, 50).expect("video");
		let quiet = link.motion.settles_at().expect("a video");
		link.motion.settle(quiet - FRAME);
		assert!(link.motion.is_video());
		link.motion.settle(quiet);
		assert!(!link.motion.is_video());
		let mut sharp = 0;
		while let Some(band) = link.motion.sharpen() {
			assert!(pixels(band) <= BAND);
			assert_eq!(usize::from(band.y) * 1000, sharp);
			sharp += pixels(band);
		}
		assert_eq!(sharp, pixels(moving));
	}

	#[test]
	fn a_change_that_waits_keeps_the_video() {
		let mut link = Link::new(1 << 20, Duration::from_millis(400));
		link.frames_until_video(rect(0, 0, 1000, 700), 50)
			.expect("video");
		let later = link.now + PAUSE * 2;
		link.motion.committed(later);
		link.motion.settle(later);
		assert!(link.motion.is_video());
	}

	#[test]
	fn a_video_grows_with_what_moves() {
		let mut link = Link::new(1 << 20, Duration::from_millis(400));
		link.frames_until_video(rect(0, 0, 100, 100), 50)
			.expect("video");
		let grown = (0..20).find_map(|_| {
			let plan = link.frame(rect(0, 0, 600, 600));
			plan.video.filter(|video| video.start)
		});
		assert_eq!(grown.expect("restarted").rect, rect(0, 0, 600, 600));
	}

	#[test]
	fn a_rectangle_without_a_hole_covers_the_rest() {
		let whole = rect(10, 10, 100, 100);
		for (hole, parts) in [
			(rect(0, 0, 5, 5), 1),
			(rect(0, 0, 200, 200), 0),
			(rect(20, 20, 10, 10), 4),
			(rect(0, 0, 30, 30), 2),
			(rect(10, 50, 100, 10), 2),
		] {
			let rest = without(whole, hole);
			assert_eq!(rest.len(), parts, "{hole:?}");
			let inside = |r: Rect, x: u16, y: u16| {
				(r.x..r.x + r.width).contains(&x) && (r.y..r.y + r.height).contains(&y)
			};
			for y in 10..110 {
				for x in 10..110 {
					let found = rest.iter().filter(|part| inside(**part, x, y)).count();
					assert_eq!(found, usize::from(!inside(hole, x, y)));
				}
			}
		}
	}

	#[test]
	fn the_rate_follows_the_link() {
		let mut now = Instant::now();
		let mut rate = Rate::new(1920 * 1080, Some(5000));
		assert_eq!(rate.kbit, 3000);
		let mut show = |rate: &mut Rate, took: u64, frames: u32| {
			for _ in 0..frames {
				now += FRAME;
				rate.shown(Duration::from_millis(took), now);
			}
		};
		show(&mut rate, 30, 60);
		assert!(rate.kbit > 6000);
		show(&mut rate, 300, 120);
		assert!(rate.kbit < 3000);
		show(&mut rate, 30, 1000);
		assert_eq!(rate.kbit, rate.limits.1);
		show(&mut rate, 60_000, 1000);
		assert!(rate.kbit < 1000);
	}
}
