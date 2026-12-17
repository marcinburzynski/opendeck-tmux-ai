//! The night sky shown on keys without a window.
//!
//! There is one endless sky, computed from a seed the way Minecraft computes its maps: what is at a position depends
//! only on the seed and the position. Every key shows the part of the sky at its place on the deck, so bands of stars
//! run on from key to key.
//!
//! Keys are small (72 px), dim and get their images as JPEG. Faint gradients turn into stains there and stars cut off
//! by an edge look like dirt, so the background is plain and stars stay clear of the edges.

use std::f32::consts::{PI, TAU};

/// Size of a key image.
const KEY: i32 = crate::render::SIZE as i32;
/// Distance between neighbouring keys. The part of the sky between them is hidden behind the deck's frame.
const PITCH: i32 = KEY + 36;
const BACKGROUND: [f32; 3] = [2.0, 3.0, 9.0];

/// The sky is divided into square cells with at most one star each.
const CELL: i32 = 22;
/// Number of brightness steps of a twinkling star. Few, because every step is a new image.
const LEVELS: f32 = 6.0;
const TWINKLE_SECONDS: f32 = 3.0;

/// There is one shooting star in each period of this many seconds.
const METEOR_PERIOD: f32 = 45.0;
const METEOR_SECONDS: f32 = 1.6;
const METEOR_TRAVEL: f32 = 3.4 * PITCH as f32;
const METEOR_TAIL: f32 = 150.0;

/// Column and row of a key.
pub type Position = (i32, i32);

/// Everything that decides what a key looks like at one moment. Equal frames are equal images.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Frame {
	seed: u64,
	position: Position,
	/// How far each star on the key is into its twinkle, out of `LEVELS`.
	levels: Vec<u8>,
	meteor: Option<Meteor>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Meteor {
	head: (i32, i32),
	/// Vector from the head to the end of the tail.
	tail: (i32, i32),
	/// Brightness out of 255.
	light: u8,
}

struct Star {
	at: (f32, f32),
	size: f32,
	/// Length of the four rays that only the brightest stars have.
	rays: f32,
	color: [f32; 3],
	/// Period and offset in seconds, for the few stars that twinkle.
	twinkle: Option<(f32, f32)>,
}

impl Frame {
	/// What the key at `position` shows after `time` seconds. `free` are all keys that show the sky.
	pub fn new(seed: u64, position: Position, time: f32, free: &[Position]) -> Self {
		Self {
			seed,
			position,
			levels: stars(seed, position).map(|star| star.level(time)).collect(),
			meteor: meteor(seed, time, free).filter(|m| m.touches(position)),
		}
	}

	/// RGB pixels of the key, row by row.
	pub fn pixels(&self) -> Vec<[u8; 3]> {
		let (left, top) = origin(self.position);
		let mut pixels = vec![BACKGROUND; (KEY * KEY) as usize];
		// Where things overlap, the brightest one wins.
		let mut draw = |center: (f32, f32), reach: f32, light_at: &dyn Fn(f32, f32) -> [f32; 3]| {
			let range = |center: f32, from: i32| {
				let first = (center - reach).floor() as i32 - from;
				let last = (center + reach).ceil() as i32 - from;
				first.max(0)..(last + 1).min(KEY)
			};
			for y in range(center.1, top) {
				for x in range(center.0, left) {
					let light = light_at((x + left) as f32, (y + top) as f32);
					let pixel = &mut pixels[(y * KEY + x) as usize];
					*pixel = std::array::from_fn(|i| pixel[i].max(light[i]));
				}
			}
		};
		for (star, level) in stars(self.seed, self.position).zip(&self.levels) {
			let twinkle = *level as f32 / LEVELS;
			draw(star.at, star.reach(), &|x, y| star.light_at(x, y, twinkle));
		}
		if let Some(m) = self.meteor {
			draw((m.head.0 as f32, m.head.1 as f32), METEOR_TAIL + 5.0, &|x, y| m.light_at(x, y));
		}
		pixels.into_iter().map(|pixel| pixel.map(|channel| channel.min(255.0) as u8)).collect()
	}
}

/// Whether a shooting star is on its way.
pub fn has_meteor(seed: u64, time: f32) -> bool {
	meteor(seed, time, &[(0, 0)]).is_some()
}

fn origin((column, row): Position) -> (i32, i32) {
	(column * PITCH, row * PITCH)
}

/// The stars on a key, always in the same order.
fn stars(seed: u64, position: Position) -> impl Iterator<Item = Star> {
	let (left, top) = origin(position);
	let cells = |from: i32| from.div_euclid(CELL)..=(from + KEY).div_euclid(CELL);
	cells(top)
		.flat_map(move |row| cells(left).map(move |column| (column, row)))
		.filter_map(move |(column, row)| Star::in_cell(seed, column, row))
		.filter_map(move |mut star| {
			let edge = [star.at.0 - left as f32, star.at.1 - top as f32]
				.into_iter()
				.map(|offset| offset.min(KEY as f32 - offset))
				.fold(f32::MAX, f32::min);
			if edge < star.rays {
				star.rays = 0.0;
			}
			(edge > star.size + 5.0).then_some(star)
		})
}

impl Star {
	fn in_cell(seed: u64, column: i32, row: i32) -> Option<Self> {
		let random = |salt: u64| unit(hash(seed ^ salt, column, row));
		let x = (column as f32 + 0.1 + 0.8 * random(1)) * CELL as f32;
		let y = (row as f32 + 0.1 + 0.8 * random(2)) * CELL as f32;
		if random(3) > density(seed, x, y) {
			return None;
		}
		// As in the real sky: the brighter, the rarer.
		let magnitude = random(4);
		let light = 0.34 + 0.24 * magnitude + 0.42 * magnitude.powi(10);
		let tint = match random(5) {
			r if r < 0.3 => [165.0, 195.0, 255.0],
			r if r < 0.45 => [255.0, 222.0, 196.0],
			_ => [232.0, 238.0, 255.0],
		};
		let bright = magnitude > 0.97;
		Some(Self {
			at: (x, y),
			size: 1.3 + 0.6 * magnitude + 1.7 * magnitude.powi(14),
			rays: if bright { 11.0 + 7.0 * random(6) } else { 0.0 },
			color: tint.map(|channel| channel * light),
			twinkle: (bright || random(7) < 0.06).then(|| (12.0 + 12.0 * random(8), 24.0 * random(9))),
		})
	}

	fn level(&self, time: f32) -> u8 {
		self.twinkle.map_or(0, |(period, offset)| {
			let progress = (time + offset) % period / TWINKLE_SECONDS;
			if progress < 1.0 { ((1.0 - (progress * TAU).cos()) / 2.0 * LEVELS).round() as u8 } else { 0 }
		})
	}

	fn reach(&self) -> f32 {
		self.rays.max(self.size + 4.0) + 1.0
	}

	/// Light at a point. `twinkle` goes from 0 to 1 and back: faint stars dim, bright ones lose their rays.
	fn light_at(&self, x: f32, y: f32, twinkle: f32) -> [f32; 3] {
		let (dx, dy) = ((x - self.at.0).abs(), (y - self.at.1).abs());
		let distance = dx.hypot(dy);
		let mut light = (self.size + 0.5 - distance).clamp(0.0, 1.0);
		if self.rays > 0.0 {
			let rays = self.rays * (1.0 - 0.6 * twinkle);
			let ray = |along: f32, across: f32| {
				let rest = (1.0 - along / rays).max(0.0);
				0.8 * rest * (1.0 - across / (2.0 * rest + 0.3)).max(0.0)
			};
			let halo = 0.28 * (1.0 - distance / rays).max(0.0).powi(2);
			light = light.max(ray(dx, dy)).max(ray(dy, dx)).max(halo) * (1.0 - 0.25 * twinkle);
		} else {
			light *= 1.0 - 0.75 * twinkle;
		}
		self.color.map(|channel| channel * light)
	}
}

/// Chance of a star: low in most places, high along winding bands like the Milky Way.
fn density(seed: u64, x: f32, y: f32) -> f32 {
	// Noise crosses zero along winding lines. Bend them a little more with finer noise.
	let winding = noise(seed ^ 31, x / 520.0, y / 520.0) + 0.22 * noise(seed ^ 32, x / 130.0, y / 130.0);
	let band = (1.0 - winding.abs() / 0.2).max(0.0);
	0.2 + 0.5 * band
}

/// The shooting star at `time`. It is aimed at one of the `free` keys, so that there is always something to see.
fn meteor(seed: u64, time: f32, free: &[Position]) -> Option<Meteor> {
	let period = (time / METEOR_PERIOD).floor();
	let random = |salt: u64| unit(hash(seed ^ salt, period as i32, 0));
	let start = 4.0 + random(11) * (METEOR_PERIOD - METEOR_SECONDS - 8.0);
	let progress = (time - period * METEOR_PERIOD - start) / METEOR_SECONDS;
	if free.is_empty() || !(0.0..1.0).contains(&progress) {
		return None;
	}
	let (x, y) = origin(free[(random(12) * free.len() as f32) as usize % free.len()]);
	let aim = |corner: i32, salt: u64| corner as f32 + KEY as f32 * (0.3 + 0.4 * random(salt));
	let angle = (15.0 + 25.0 * random(13)).to_radians();
	let direction = (if random(14) < 0.5 { -angle.cos() } else { angle.cos() }, angle.sin());
	let travelled = (progress - 0.5) * METEOR_TRAVEL;
	let point = |from: f32, direction: f32, distance: f32| (from + direction * distance).round() as i32;
	Some(Meteor {
		head: (point(aim(x, 15), direction.0, travelled), point(aim(y, 16), direction.1, travelled)),
		tail: (point(0.0, direction.0, -METEOR_TAIL), point(0.0, direction.1, -METEOR_TAIL)),
		light: ((progress * PI).sin() * 235.0) as u8,
	})
}

impl Meteor {
	/// Whether any of it is on the key at `position`.
	fn touches(&self, position: Position) -> bool {
		let (left, top) = origin(position);
		let overlaps = |head: i32, tail: i32, from: i32| {
			head.max(head + tail) >= from - 5 && head.min(head + tail) <= from + KEY + 5
		};
		overlaps(self.head.0, self.tail.0, left) && overlaps(self.head.1, self.tail.1, top)
	}

	fn light_at(&self, x: f32, y: f32) -> [f32; 3] {
		let (dx, dy) = (x - self.head.0 as f32, y - self.head.1 as f32);
		let (tx, ty) = (self.tail.0 as f32, self.tail.1 as f32);
		// 0 at the head, 1 at the end of the tail
		let along = ((dx * tx + dy * ty) / (tx * tx + ty * ty)).clamp(0.0, 1.0);
		let distance = (dx - along * tx).hypot(dy - along * ty);
		let width = 3.2 * (1.0 - along) + 0.6;
		let light = self.light as f32 / 255.0 * (1.0 - along).powf(1.5) * (1.0 - distance / width).max(0.0);
		[215.0, 228.0, 255.0].map(|channel| channel * light)
	}
}

/// Perlin noise: smooth random values from about -1 to 1.
fn noise(seed: u64, x: f32, y: f32) -> f32 {
	let (column, row) = (x.floor(), y.floor());
	let (dx, dy) = (x - column, y - row);
	let corner = |cx: i32, cy: i32| {
		let angle = TAU * unit(hash(seed, column as i32 + cx, row as i32 + cy));
		angle.cos() * (dx - cx as f32) + angle.sin() * (dy - cy as f32)
	};
	let fade = |t: f32| t * t * t * (t * (t * 6.0 - 15.0) + 10.0);
	let mix = |a: f32, b: f32, t: f32| a + (b - a) * t;
	let (u, v) = (fade(dx), fade(dy));
	mix(mix(corner(0, 0), corner(1, 0), u), mix(corner(0, 1), corner(1, 1), u), v) * std::f32::consts::SQRT_2
}

/// Well-mixed bits for a position (splitmix64).
fn hash(seed: u64, x: i32, y: i32) -> u64 {
	let mix = |mut z: u64| {
		z = z.wrapping_add(0x9e37_79b9_7f4a_7c15);
		z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
		z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
		z ^ (z >> 31)
	};
	mix(mix(mix(seed) ^ x as u32 as u64) ^ y as u32 as u64)
}

/// Turn a hash into a number from 0 up to 1.
fn unit(hash: u64) -> f32 {
	(hash >> 40) as f32 / (1u64 << 24) as f32
}

#[cfg(test)]
mod tests {
	use super::*;

	const SEED: u64 = 7;

	fn meteor_time() -> f32 {
		(0..450).map(|i| i as f32 / 10.0).find(|&t| has_meteor(SEED, t)).unwrap() + METEOR_SECONDS / 2.0
	}

	#[test]
	fn meteors_run_on_from_key_to_key() {
		let free = [(0, 0), (1, 0), (2, 0)];
		let frames = (0..4500).map(|i| free.map(|p| Frame::new(SEED, p, i as f32 / 10.0, &free).meteor));
		let mut shared = 0;
		for meteors in frames {
			let mut seen = meteors.iter().flatten();
			if let Some(first) = seen.next() {
				assert!(seen.all(|other| other == first && { shared += 1; true }));
			}
		}
		assert!(shared > 0);
	}

	#[test]
	fn no_two_keys_or_seeds_look_the_same() {
		let mut seen = std::collections::HashSet::new();
		for seed in [1, 2] {
			for row in 0..4 {
				for column in 0..8 {
					assert!(seen.insert(Frame::new(seed, (column, row), 0.0, &[]).pixels()));
				}
			}
		}
	}

	#[test]
	fn is_mostly_still_and_meteors_pass_a_free_key() {
		let frames: Vec<Frame> = (0..3000).map(|i| Frame::new(SEED, (2, 1), i as f32 / 10.0, &[(2, 1)])).collect();
		let changes = frames.windows(2).filter(|w| w[0] != w[1]).count();
		assert!(changes < 600, "{changes} changes in 300 s");
		let visible = frames.windows(2).filter(|w| w[0].meteor.is_none() && w[1].meteor.is_some()).count();
		assert!((5..=7).contains(&visible), "{visible} meteors in 300 s");
	}

	#[test]
	fn nothing_is_cut_off_by_an_edge() {
		for column in 0..100 {
			let pixels = Frame::new(SEED, (column, 0), 0.0, &[]).pixels();
			let background = BACKGROUND.map(|channel| channel as u8);
			for i in 0..KEY as usize {
				let size = KEY as usize;
				for at in [i, i * size, i * size + size - 1, (size - 1) * size + i] {
					assert_eq!(pixels[at], background, "key {column}, pixel {at}");
				}
			}
		}
	}

	/// `TMUXDECK_PREVIEW=dir cargo test preview` writes the frames of a 5x3 deck around a shooting star.
	#[test]
	fn preview() {
		let Ok(dir) = std::env::var("TMUXDECK_PREVIEW") else { return };
		let free: Vec<Position> = (0..15).map(|i| (i % 5, i / 5)).collect();
		for i in 0..50 {
			let time = meteor_time() - 2.5 + i as f32 / 10.0;
			for &(column, row) in &free {
				let frame = Frame::new(SEED, (column, row), time, &free);
				let png = crate::render::Tile::Sky(frame).png();
				std::fs::write(format!("{dir}/sky-{i:02}-{row}{column}.png"), png).unwrap();
			}
		}
	}
}
