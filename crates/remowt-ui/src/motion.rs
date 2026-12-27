use std::time::{Duration, Instant};

const EASE: [(f32, f32); 2] = [(0.25, 0.1), (0.25, 1.0)];

fn bezier(a: f32, b: f32, t: f32) -> f32 {
	let left = 1.0 - t;
	3.0 * left * left * t * a + 3.0 * left * t * t * b + t * t * t
}

/// `ease` of https://www.w3.org/TR/css-easing-1/#valdef-cubic-bezier-easing-function-ease
pub fn ease(progress: f32) -> f32 {
	if progress <= 0.0 {
		return 0.0;
	}
	if progress >= 1.0 {
		return 1.0;
	}
	let [(x1, y1), (x2, y2)] = EASE;
	let (mut low, mut high) = (0.0, 1.0);
	for _ in 0..20 {
		let middle = (low + high) / 2.0;
		if bezier(x1, x2, middle) < progress {
			low = middle;
		} else {
			high = middle;
		}
	}
	bezier(y1, y2, low)
}

#[derive(Debug, Clone, Copy)]
pub struct Transition {
	from: f32,
	to: f32,
	start: Option<Instant>,
	duration: Duration,
	length: Duration,
}

impl Transition {
	pub fn new(duration: Duration) -> Self {
		Self {
			from: 0.0,
			to: 0.0,
			start: None,
			duration,
			length: duration,
		}
	}

	pub fn turn(&mut self, on: bool, now: Instant) {
		let to = if on { 1.0 } else { 0.0 };
		if to == self.to {
			return;
		}
		self.from = self.value(now);
		self.to = to;
		self.start = Some(now);
		self.length = self.duration.mul_f32((self.to - self.from).abs());
	}

	pub fn value(&self, now: Instant) -> f32 {
		match self.start {
			Some(start) if self.runs(now) => {
				let passed = now.saturating_duration_since(start);
				let progress = passed.as_secs_f32() / self.length.as_secs_f32();
				self.from + (self.to - self.from) * ease(progress)
			}
			_ => self.to,
		}
	}

	pub fn runs(&self, now: Instant) -> bool {
		self.start
			.is_some_and(|start| now.saturating_duration_since(start) < self.length)
	}
}

#[cfg(test)]
mod tests {
	use std::time::{Duration, Instant};

	use super::{Transition, ease};

	#[test]
	fn ease_is_that_of_css() {
		for (progress, expected) in [
			(0.0, 0.0),
			(0.25, 0.4085),
			(0.5, 0.8024),
			(0.75, 0.9605),
			(1.0, 1.0),
		] {
			assert!((ease(progress) - expected).abs() < 0.001, "{progress}");
		}
	}

	#[test]
	fn a_transition_turns_back_from_where_it_is() {
		let start = Instant::now();
		let at = |ms| start + Duration::from_millis(ms);
		let mut transition = Transition::new(Duration::from_millis(200));
		assert_eq!(transition.value(start), 0.0);
		transition.turn(true, start);
		assert_eq!(transition.value(start), 0.0);
		assert!(transition.runs(at(199)));
		let half = transition.value(at(50));
		assert!(half > 0.3 && half < 0.5, "{half}");
		transition.turn(false, at(50));
		assert_eq!(transition.value(at(50)), half);
		assert!(!transition.runs(at(150)));
		assert_eq!(transition.value(at(150)), 0.0);
	}
}
