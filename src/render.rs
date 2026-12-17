//! Draws key images. Keys are 72 px wide on most decks, so everything is big and in strong colours.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use base64::Engine;
use resvg::tiny_skia::{FilterQuality, Pixmap, PixmapPaint, PremultipliedColorU8, Transform};
use resvg::usvg::{Options, Tree, fontdb};

use crate::agents::{Agent, Context, Kind, Status};
use crate::nvim::{Changes, Nvim};
use crate::sky;
use crate::usage::{Meter, State, Usage};

pub const SIZE: u32 = 144;
const LOGO: u32 = 50;
const FONT: &[u8] = include_bytes!("../assets/DejaVuSans-Bold.ttf");

const GREEN: &str = "#3ddc84";
const AMBER: &str = "#ffb000";
const RED: &str = "#ff5449";
const GREY: &str = "#8b93a7";
const CYAN: &str = "#2fd6c8";

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Tile {
	/// A key without a window.
	Sky(sky::Frame),
	Window {
		/// `session:index`, as in tmux targets.
		target: String,
		name: String,
		on_screen: bool,
		agent: Option<Agent>,
		/// Not shown if there is an agent.
		nvim: Option<Nvim>,
		/// Whether a question is in the bright half of its blink.
		lit: bool,
	},
	/// Key that flips to the next page when there are more windows than keys.
	More { page: usize, pages: usize },
	/// Usage limits of an agent.
	Usage(Usage),
}

static OPTIONS: LazyLock<Options<'static>> = LazyLock::new(|| {
	let mut fonts = fontdb::Database::new();
	fonts.load_font_data(FONT.to_vec());
	Options {
		font_family: "DejaVu Sans".into(),
		fontdb: Arc::new(fonts),
		..Default::default()
	}
});

static LOGOS: LazyLock<HashMap<Kind, Pixmap>> = LazyLock::new(|| {
	Kind::ALL
		.into_iter()
		.map(|kind| {
			let svg = match kind {
				Kind::Claude => include_str!("../assets/logos/claude.svg"),
				Kind::Codex => include_str!("../assets/logos/codex.svg"),
				Kind::OpenCode => include_str!("../assets/logos/opencode.svg"),
				Kind::Agy => include_str!("../assets/logos/agy.svg"),
			};
			(kind, rasterize(svg, LOGO))
		})
		.collect()
});

static NVIM_LOGO: LazyLock<Pixmap> = LazyLock::new(|| rasterize(include_str!("../assets/logos/nvim.svg"), LOGO));

/// Render an SVG into a square image.
fn rasterize(svg: &str, size: u32) -> Pixmap {
	let tree = Tree::from_str(svg, &OPTIONS).expect("generated SVG is valid");
	let mut pixmap = Pixmap::new(size, size).expect("size is not zero");
	let scale = size as f32 / tree.size().width().max(tree.size().height());
	resvg::render(&tree, Transform::from_scale(scale, scale), &mut pixmap.as_mut());
	pixmap
}

impl Tile {
	pub fn png(&self) -> Vec<u8> {
		let mut pixmap = match self {
			Tile::Sky(frame) => {
				let mut pixmap = Pixmap::new(SIZE, SIZE).expect("size is not zero");
				for (pixel, [r, g, b]) in pixmap.pixels_mut().iter_mut().zip(frame.pixels()) {
					*pixel = PremultipliedColorU8::from_rgba(r, g, b, 255).expect("opaque colours are always valid");
				}
				pixmap
			}
			_ => rasterize(&self.svg(), SIZE),
		};
		let logo = match self {
			Tile::Window { agent: Some(agent), .. } => Some(&LOGOS[&agent.kind]),
			Tile::Window { nvim: Some(_), .. } => Some(&*NVIM_LOGO),
			Tile::Usage(usage) => Some(&LOGOS[&usage.kind]),
			_ => None,
		};
		if let Some(logo) = logo {
			// Rings need more room than status icons.
			let scale = if matches!(self, Tile::Usage(_)) { 0.7 } else { 1.0 };
			let paint = PixmapPaint { quality: FilterQuality::Bilinear, ..Default::default() };
			pixmap.draw_pixmap(0, 0, logo.as_ref(), &paint, Transform::from_row(scale, 0.0, 0.0, scale, 10.0, 10.0), None);
		}
		if let Tile::Window { agent: Some(Agent { shells: shells @ 1.., .. }), on_screen, .. } = self {
			let badge = rasterize(&svg(&shell_badge(*shells, background(*on_screen))), SIZE);
			pixmap.draw_pixmap(0, 0, badge.as_ref(), &PixmapPaint::default(), Transform::identity(), None);
		}
		pixmap.encode_png().expect("encoding to memory does not fail")
	}

	pub fn data_uri(&self) -> String {
		let png = base64::engine::general_purpose::STANDARD.encode(self.png());
		format!("data:image/png;base64,{png}")
	}

	fn svg(&self) -> String {
		let body = match self {
			Tile::Sky(_) => String::new(),
			Tile::More { page, pages } => format!(
				r##"<path d="M54 34l36 32-36 32" fill="none" stroke="#fff" stroke-width="12" stroke-linecap="round" stroke-linejoin="round"/>{}"##,
				text(72, 130, 24, GREY, &format!("{page}/{pages}"))
			),
			Tile::Usage(usage) => {
				let frame = r##"<rect x="3" y="3" width="138" height="138" rx="16" fill="#14161c" stroke="#2b2f3a" stroke-width="6"/>"##;
				let content = match &usage.state {
					State::Unknown => label("press to load", 56, 134),
					State::Asking => text(72, 106, 28, GREY, "…"),
					State::Failed => label("no data", 56, 134),
					State::Known { meters, .. } if meters.is_empty() => label("no limits", 56, 134),
					State::Known { meters, reset, asking, stale } => {
						let reset = match reset {
							_ if *asking => text(28, 80, 28, "#fff", "…"),
							Some(reset) => text(28, 68, 14, GREY, "in") + &text(28, 88, 18, GREY, reset),
							None => String::new(),
						};
						rings(meters, *stale) + &reset + &percentages(meters, *stale)
					}
				};
				format!("{frame}{content}")
			}
			Tile::Window { target, name, on_screen, agent, nvim, lit } => {
				let asking = agent.as_ref().is_some_and(|a| a.status == Status::Question);
				let background = background(*on_screen);
				let border = match (asking && *lit, *on_screen) {
					(true, _) => AMBER,
					(false, true) => "#6ea0ff",
					(false, false) => "#2b2f3a",
				};
				let mut body = format!(
					r#"<rect x="3" y="3" width="138" height="138" rx="16" fill="{background}" stroke="{border}" stroke-width="6"/>"#
				);
				match (agent, nvim) {
					(Some(agent), _) => {
						body += &status_icon(agent.status, *lit);
						body += &label(name, 64, if agent.context.is_some() { 108 } else { 134 });
						if let Some(context) = agent.context {
							body += &context_bar(context);
						}
					}
					(None, Some(nvim)) => {
						if let Some(changes) = nvim.changes {
							body += &changed_lines(changes);
						}
						body += &label(name, 64, 134);
					}
					(None, None) => {
						body += &text(72, 36, 24, GREY, &fit(target, 24, 124.0));
						body += &label(name, 44, 132);
					}
				}
				body
			}
		};
		svg(&format!(r##"<rect width="{SIZE}" height="{SIZE}" fill="#000"/>{body}"##))
	}
}

fn svg(body: &str) -> String {
	format!(r#"<svg xmlns="http://www.w3.org/2000/svg" width="{SIZE}" height="{SIZE}">{body}</svg>"#)
}

fn background(on_screen: bool) -> &'static str {
	if on_screen { "#24324f" } else { "#14161c" }
}

/// A shell prompt with the number of commands in the background, on the lower corner of the logo.
fn shell_badge(shells: usize, background: &str) -> String {
	let count = if shells > 9 { "9+".into() } else { shells.to_string() };
	let width = if shells > 9 { 46 } else { 34 };
	let left = 68 - width;
	format!(
		r##"<rect x="{left}" y="40" width="{width}" height="24" rx="8" fill="{CYAN}" stroke="{background}" stroke-width="3"/><path d="M{} 47l5 5-5 5" fill="none" stroke="#06201e" stroke-width="3.5" stroke-linecap="round" stroke-linejoin="round"/>{}"##,
		left + 7,
		text(left + 15 + (width - 18) / 2, 59, 19, "#06201e", &count)
	)
}

fn status_icon(status: Status, lit: bool) -> String {
	match status {
		Status::Unknown => String::new(),
		// Moon
		Status::Idle => format!(r#"<path d="M110 14a22 22 0 1 0 20 32a19 19 0 0 1 -20 -32z" fill="{GREY}"/>"#),
		// Play button
		Status::Running { subagents: 0 } => format!(
			r##"<circle cx="109" cy="35" r="23" fill="{GREEN}"/><path d="M102 23l19 12-19 12z" fill="#0b1a11"/>"##
		),
		// One node feeding several, with their number
		Status::Running { subagents } => format!(
			r##"<g stroke="{GREEN}" stroke-width="4" fill="{GREEN}"><path d="M76 35L92 18M76 35H92M76 35L92 52" fill="none"/><circle cx="75" cy="35" r="5"/><circle cx="92" cy="18" r="3"/><circle cx="92" cy="35" r="3"/><circle cx="92" cy="52" r="3"/></g>{}"##,
			text(117, 47, if subagents > 9 { 24 } else { 36 }, GREEN, &subagents.min(99).to_string())
		),
		Status::Question => {
			let (fill, mark) = if lit { (AMBER, "#241800") } else { ("#3a2c08", AMBER) };
			format!(
				r#"<circle cx="109" cy="35" r="25" fill="{fill}"/>{}"#,
				text(109, 49, 40, mark, "?")
			)
		}
	}
}

/// Added lines above removed ones, in the corner where agents have their status.
fn changed_lines(changes: Changes) -> String {
	let line = |y, sign, count, color| {
		let content = format!("{sign}{}", tokens(count));
		let size = [26, 22, 18].into_iter().find(|&size| width(&content, size) <= 68.0).unwrap_or(16);
		text(99, y, size, if count > 0 { color } else { GREY }, &content)
	};
	line(32, '+', changes.added, GREEN) + &line(58, '−', changes.removed, RED)
}

/// One ring per limit, the first one outside. A closed ring is a limit that is used up.
fn rings(meters: &[Meter], stale: bool) -> String {
	const RADIUS: f32 = 42.0;
	let pitch = (36.0 / meters.len() as f32).min(12.0);
	let thickness = pitch - 2.5;
	let ring = |(i, meter): (usize, &Meter)| {
		let radius = RADIUS - thickness / 2.0 - i as f32 * pitch;
		let circle = |color, dashes: &str| {
			format!(
				r#"<circle cx="93" cy="53" r="{radius}" fill="none" stroke="{color}" stroke-width="{thickness}" transform="rotate(-90 93 53)" {dashes}/>"#
			)
		};
		let length = std::f32::consts::TAU * radius;
		let color = if stale { GREY } else { level(f64::from(meter.percent) / 100.0) };
		let used = match meter.percent {
			0 => String::new(),
			100.. => circle(color, ""),
			// Round ends stick out of the dash. Keep them inside of what is used, so that 95% does not look like 100%.
			percent => {
				let dash = (length * f32::from(percent) / 100.0 - thickness).max(0.01);
				let offset = -thickness / 2.0;
				circle(
					color,
					&format!(r#"stroke-linecap="round" stroke-dasharray="{dash} {length}" stroke-dashoffset="{offset}""#),
				)
			}
		};
		circle("#3a4050", "") + &used
	};
	meters.iter().enumerate().map(ring).collect()
}

/// A column per limit, in the order of the rings.
fn percentages(meters: &[Meter], stale: bool) -> String {
	let column_width = 130 / meters.len() as u32;
	let fitting = |content: &str, sizes: &[u32]| {
		sizes.iter().copied().find(|&size| width(content, size) <= column_width as f32 - 3.0)
	};
	// All numbers get the size of the widest one, and lose their % if it would make them too small.
	let widest = meters.iter().map(|meter| meter.percent).max().unwrap_or_default();
	let (size, sign) = fitting(&format!("{widest}%"), &[22, 20, 18, 16])
		.map_or_else(|| (fitting(&widest.to_string(), &[20, 18, 16]).unwrap_or(14), ""), |size| (size, "%"));
	let color = if stale { GREY } else { "#fff" };
	let column = |(i, meter): (usize, &Meter)| {
		let x = 7 + column_width * i as u32 + column_width / 2;
		let label_size = fitting(&meter.label, &[16, 15, 14, 13]).unwrap_or(12);
		let label = fit(&meter.label, label_size, column_width as f32);
		text(x, 112, label_size, GREY, &label) + &text(x, 132, size, color, &format!("{}{sign}", meter.percent))
	};
	meters.iter().enumerate().map(column).collect()
}

/// Colour for how full something is.
fn level(ratio: f64) -> &'static str {
	match ratio {
		r if r >= 0.85 => RED,
		r if r >= 0.6 => AMBER,
		_ => GREEN,
	}
}

fn context_bar(context: Context) -> String {
	let ratio = (context.used as f64 / context.window.max(1) as f64).min(1.0);
	let color = level(ratio);
	let numbers = format!("{}/{}", tokens(context.used), tokens(context.window));
	format!(
		r##"{}<rect x="12" y="127" width="120" height="8" rx="4" fill="#3a4050"/><rect x="12" y="127" width="{:.0}" height="8" rx="4" fill="{color}"/>"##,
		text(72, 122, 18, "#dfe4f0", &numbers),
		(120.0 * ratio).max(8.0)
	)
}

/// 950 -> "950", 71_738 -> "72k", 1_000_000 -> "1M", 1_048_576 -> "1M", 1_250_000 -> "1.3M"
fn tokens(n: u64) -> String {
	match n {
		0..1_000 => n.to_string(),
		1_000..999_500 => format!("{:.0}k", n as f64 / 1e3),
		_ => format!("{:.1}M", n as f64 / 1e6).replace(".0M", "M"),
	}
}

/// A name on one or two lines, centred between `top` and `bottom`.
fn label(name: &str, top: u32, bottom: u32) -> String {
	const WIDTH: f32 = 126.0;
	let middle = (top + bottom) / 2;
	for size in [28, 24, 22] {
		if width(name, size) <= WIDTH {
			return text(72, middle + size * 3 / 8, size, "#fff", name);
		}
	}
	// Two lines, squeezed sideways to get a few more letters in.
	const SQUEEZE: f32 = 0.85;
	let size = 20;
	let max = WIDTH / SQUEEZE;
	let (mut first, mut second) = split(name, size, max);
	if width(&second, size) > max {
		(first, second) = split(&without_fillers(name), size, max);
	}
	format!(
		r#"<g transform="translate({:.1}) scale({SQUEEZE} 1)">{}{}</g>"#,
		72.0 * (1.0 - SQUEEZE),
		text(72, middle - 6, size, "#fff", &first),
		text(72, middle + size - 6, size, "#fff", &fit(&second, size, max))
	)
}

/// Shorten a title by dropping words that carry little meaning.
fn without_fillers(name: &str) -> String {
	const FILLERS: [&str; 16] = [
		"a", "an", "and", "as", "at", "by", "for", "from", "in", "into", "of", "on", "or", "the", "to", "with",
	];
	let words: Vec<&str> = name
		.split_whitespace()
		.filter(|word| !FILLERS.contains(&word.to_lowercase().as_str()))
		.collect();
	words.join(" ")
}

/// Split where the first line is as full as possible, preferably between words or at a capital inside one.
fn split(name: &str, size: u32, max: f32) -> (String, String) {
	let fits = |end: usize| width(name[..end].trim_end(), size) <= max;
	let ends = || name.char_indices().map(|(i, c)| (i + c.len_utf8(), c));
	let between_words = |end: usize, c: char| {
		!c.is_alphanumeric() || (c.is_lowercase() && name[end..].starts_with(char::is_uppercase))
	};
	let after_word = ends().rfind(|&(end, c)| between_words(end, c) && fits(end));
	let anywhere = ends().rfind(|&(end, _)| fits(end));
	let end = after_word.or(anywhere).map_or(name.len(), |(end, _)| end);
	(name[..end].trim().into(), name[end..].trim().into())
}

/// Cut text off with an ellipsis if it is too wide.
fn fit(content: &str, size: u32, max: f32) -> String {
	if width(content, size) <= max {
		return content.into();
	}
	let mut short = content.to_string();
	while short.pop().is_some() {
		let candidate = format!("{}…", short.trim_end());
		if width(&candidate, size) <= max {
			return candidate;
		}
	}
	String::new()
}

fn width(content: &str, size: u32) -> f32 {
	static FACE: LazyLock<ttf_parser::Face<'static>> =
		LazyLock::new(|| ttf_parser::Face::parse(FONT, 0).expect("bundled font is valid"));
	let units: u32 = content
		.chars()
		.map(|c| {
			FACE.glyph_index(c)
				.and_then(|glyph| FACE.glyph_hor_advance(glyph))
				.map_or(FACE.units_per_em() as u32, u32::from)
		})
		.sum();
	units as f32 * size as f32 / FACE.units_per_em() as f32
}

fn text(x: u32, y: u32, size: u32, color: &str, content: &str) -> String {
	let content: String = content
		.chars()
		.filter(|c| !c.is_control())
		.map(|c| match c {
			'&' => "&amp;".into(),
			'<' => "&lt;".into(),
			'>' => "&gt;".into(),
			c => c.to_string(),
		})
		.collect();
	format!(
		r#"<text x="{x}" y="{y}" font-size="{size}" font-weight="bold" text-anchor="middle" fill="{color}">{content}</text>"#
	)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn formats_tokens() {
		let all = [950, 71_738, 999_600, 1_000_000, 1_048_576, 1_250_000].map(tokens);
		assert_eq!(all, ["950", "72k", "1M", "1M", "1M", "1.2M"]);
	}

	#[test]
	fn long_names_stay_inside_the_key() {
		for name in ["stream-deck-tmux-ai", "averyveryverylongnamewithoutbreaks", "żółć — 日本語 <&>"] {
			let (a, b) = split(name, 19, 126.0);
			assert!(width(&a, 19) <= 126.0 && width(&fit(&b, 19, 126.0), 19) <= 126.0, "{a} / {b}");
		}
		assert_eq!(split("stream-deck-tmux-ai", 19, 126.0).1, "deck-tmux-ai");
	}

	#[test]
	fn shortens_titles() {
		assert_eq!(without_fillers("Review of the PR for Codex"), "Review PR Codex");
		assert_eq!(split("useFamiSearchParams hook", 20, 148.0).0, "useFami");
	}

	/// `TMUXDECK_PREVIEW=dir cargo test preview` writes one image per kind of tile.
	#[test]
	fn preview() {
		let window = |name: &str, on_screen, agent| Tile::Window {
			target: "0:1".into(),
			name: name.into(),
			on_screen,
			agent,
			nvim: None,
			lit: true,
		};
		let editor = |name: &str, on_screen, changes: Option<(u64, u64)>| Tile::Window {
			target: "0:1".into(),
			name: name.into(),
			on_screen,
			agent: None,
			nvim: Some(Nvim { changes: changes.map(|(added, removed)| Changes { added, removed }) }),
			lit: true,
		};
		let agent = |kind, status, used, window| {
			Some(Agent {
				kind,
				status,
				context: Some(Context { used, window }),
				shells: 0,
			})
		};
		let shells = |shells, agent: Option<Agent>| agent.map(|agent| Agent { shells, ..agent });
		let question = window("LSP status and BrowserMCP installation", false, agent(Kind::OpenCode, Status::Question, 24_150, 1_000_000));
		let mut dark = question.clone();
		if let Tile::Window { lit, .. } = &mut dark {
			*lit = false;
		}
		let usage = |kind, meters: &[(&str, u8)], reset: Option<&str>, stale| {
			let meters = meters.iter().map(|&(label, percent)| Meter { label: label.into(), percent }).collect();
			Tile::Usage(Usage { kind, state: State::Known { meters, reset: reset.map(Into::into), asking: stale, stale } })
		};
		let tiles = [
			editor("FAM-861_pass_details_page", false, Some((30, 2))),
			editor("main", true, Some((0, 0))),
			editor("fix/a-very-long-branch-name-that-does-not-fit", false, Some((1_234, 987))),
			editor("notes", false, None),
			window("just", true, None),
			window("a <long> & odd name", false, None),
			window("PTD-M2 event link state duplication", false, agent(Kind::Claude, Status::Idle, 71_738, 1_000_000)),
			window("useFamiSearchParams hook usage", true, agent(Kind::Claude, Status::Running { subagents: 0 }, 640_000, 1_000_000)),
			window("Specify pass type details page", false, agent(Kind::Codex, Status::Running { subagents: 2 }, 230_000, 258_400)),
			window("Review Refi PR 683", false, agent(Kind::Agy, Status::Running { subagents: 12 }, 25_973, 512_000)),
			question,
			dark,
			window("fresh", false, Some(Agent { kind: Kind::Codex, status: Status::Idle, context: None, shells: 0 })),
			window("Pass details toggle", false, shells(1, agent(Kind::Claude, Status::Idle, 71_738, 1_000_000))),
			window("Background script count indicator", true, shells(2, agent(Kind::Codex, Status::Running { subagents: 0 }, 640_000, 1_000_000))),
			window("Review Refi PR 683", false, shells(3, agent(Kind::OpenCode, Status::Running { subagents: 12 }, 25_973, 512_000))),
			window("Dev servers", true, shells(12, agent(Kind::Agy, Status::Question, 25_973, 512_000))),
			Tile::More { page: 1, pages: 2 },
			Tile::Sky(sky::Frame::new(1, (0, 0), 0.0, &[])),
			usage(Kind::Claude, &[("5h", 24), ("7d", 10)], Some("3d"), false),
			usage(Kind::Codex, &[("5h", 1), ("7d", 49)], Some("2d"), false),
			usage(Kind::OpenCode, &[("5h", 100), ("7d", 95), ("30d", 62)], Some("47m"), false),
			usage(Kind::Agy, &[("5h", 0), ("5h*", 35), ("7d", 87), ("7d*", 0)], Some("11h"), false),
			usage(Kind::Agy, &[("5h", 100), ("5h*", 100), ("7d", 100), ("7d*", 100)], Some("11h"), true),
			Tile::Usage(Usage { kind: Kind::Claude, state: State::Unknown }),
			Tile::Usage(Usage { kind: Kind::Codex, state: State::Failed }),
			usage(Kind::OpenCode, &[], None, false),
		];
		for (i, tile) in tiles.iter().enumerate() {
			let png = tile.png();
			assert!(png.starts_with(b"\x89PNG"));
			if let Ok(dir) = std::env::var("TMUXDECK_PREVIEW") {
				std::fs::write(format!("{dir}/{i:02}.png"), png).unwrap();
			}
		}
	}
}
