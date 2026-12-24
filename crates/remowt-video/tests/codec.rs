use std::time::Duration;

use remowt_video::{Decoder, Encoder, Error};

const WIDTH: u32 = 320;
const HEIGHT: u32 = 180;
const FRAME: Duration = Duration::from_millis(16);

fn picture(at: u32) -> Vec<u32> {
	(0..WIDTH * HEIGHT)
		.map(|i| {
			let (x, y) = (i % WIDTH, i / WIDTH);
			let bright = (x + at * 3) % 256;
			0xff00_0000 | bright << 16 | (y + 40) << 8 | 0x60
		})
		.collect()
}

fn difference(a: &[u32], b: &[u32]) -> f64 {
	let of = |a: u32, b: u32| {
		let channel = |shift: u32| (a >> shift & 0xff).abs_diff(b >> shift & 0xff);
		f64::from(channel(0) + channel(8) + channel(16)) / 3.0
	};
	assert_eq!(a.len(), b.len());
	a.iter().zip(b).map(|(a, b)| of(*a, *b)).sum::<f64>() / a.len() as f64
}

#[test]
fn moving_pictures_come_back_alike() {
	let mut encoder = Encoder::new(WIDTH, HEIGHT, 4000).expect("encoder");
	let mut decoder = Decoder::new(WIDTH, HEIGHT).expect("decoder");
	for at in 0..30 {
		let sent = picture(at);
		let data = encoder
			.encode(&sent, 4000 - at * 50, FRAME)
			.expect("encoded");
		assert!(data.len() < sent.len());
		let mut got = vec![0; sent.len()];
		decoder.decode(&data, &mut got).expect("decoded");
		assert!(difference(&sent, &got) < 8.0, "picture {at}");
	}
}

#[test]
fn odd_or_empty_sizes_are_refused() {
	for (width, height) in [(0, 2), (3, 2), (2, 16386)] {
		assert!(matches!(
			Encoder::new(width, height, 100),
			Err(Error::Size(..))
		));
		assert!(matches!(Decoder::new(width, height), Err(Error::Size(..))));
	}
}

#[test]
fn transparent_pictures_are_refused() {
	let mut encoder = Encoder::new(WIDTH, HEIGHT, 1000).expect("encoder");
	let mut sent = picture(0);
	sent[77] = 0;
	let refused = encoder.encode(&sent, 1000, FRAME);
	assert!(matches!(refused, Err(Error::Transparent)));
}

#[test]
fn a_video_of_another_size_is_refused() {
	let mut encoder = Encoder::new(WIDTH, HEIGHT, 1000).expect("encoder");
	let data = encoder.encode(&picture(0), 1000, FRAME).expect("encoded");
	let mut decoder = Decoder::new(WIDTH, HEIGHT + 2).expect("decoder");
	let mut pixels = vec![0; (WIDTH * (HEIGHT + 2)) as usize];
	let refused = decoder.decode(&data, &mut pixels);
	assert!(matches!(refused, Err(Error::OtherSize(..))));
}

#[test]
fn damaged_videos_never_crash() {
	let mut encoder = Encoder::new(WIDTH, HEIGHT, 2000).expect("encoder");
	let video: Vec<Vec<u8>> = (0..4)
		.map(|at| encoder.encode(&picture(at), 2000, FRAME).expect("encoded"))
		.collect();
	let mut random = 0x2545_f491_4f6c_dd1du64;
	let mut next = |limit: usize| {
		random ^= random << 13;
		random ^= random >> 7;
		random ^= random << 17;
		(random % limit as u64) as usize
	};
	let mut refused = 0;
	let mut pixels = picture(0);
	for _ in 0..400 {
		let mut decoder = Decoder::new(WIDTH, HEIGHT).expect("decoder");
		let broken = next(video.len());
		for (at, data) in video.iter().enumerate() {
			let mut data = data.clone();
			if at == broken {
				for _ in 0..=next(4) {
					let byte = next(data.len());
					data[byte] ^= 1 << next(8);
				}
				data.truncate(1 + next(data.len() * 4).min(data.len() - 1));
			}
			if decoder.decode(&data, &mut pixels).is_err() {
				refused += 1;
				break;
			}
		}
	}
	assert!(refused > 0);
	let mut decoder = Decoder::new(WIDTH, HEIGHT).expect("decoder");
	assert!(decoder.decode(&[], &mut pixels).is_err());
}
