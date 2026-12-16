//! Draws key images. Keys are 72 px wide on most decks, so everything is big and in strong colours.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use base64::Engine;
use resvg::tiny_skia::{Pixmap, PixmapPaint, Transform};
use resvg::usvg::{Options, Tree, fontdb};

use crate::agents::{Agent, Context, Kind, Status};

const SIZE: u32 = 144;
const LOGO: u32 = 50;
const FONT: &[u8] = include_bytes!("../assets/DejaVuSans-Bold.ttf");

const GREEN: &str = "#3ddc84";
const AMBER: &str = "#ffb000";
const RED: &str = "#ff5449";
const GREY: &str = "#8b93a7";

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Tile {
	/// A key without a window.
	Empty,
	Window {
		/// `session:index`, as in tmux targets.
		target: String,
		name: String,
		on_screen: bool,
		agent: Option<Agent>,
		/// Whether a question is in the bright half of its blink.
		lit: bool,
	},
	/// Key that flips to the next page when there are more windows than keys.
	More { page: usize, pages: usize },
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
		let mut pixmap = rasterize(&self.svg(), SIZE);
		if let Tile::Window { agent: Some(agent), .. } = self {
			let logo = LOGOS[&agent.kind].as_ref();
			pixmap.draw_pixmap(10, 10, logo, &PixmapPaint::default(), Transform::identity(), None);
		}
		pixmap.encode_png().expect("encoding to memory does not fail")
	}

	pub fn data_uri(&self) -> String {
		let png = base64::engine::general_purpose::STANDARD.encode(self.png());
		format!("data:image/png;base64,{png}")
	}

	fn svg(&self) -> String {
		let body = match self {
			Tile::Empty => String::new(),
			Tile::More { page, pages } => format!(
				r##"<path d="M54 34l36 32-36 32" fill="none" stroke="#fff" stroke-width="12" stroke-linecap="round" stroke-linejoin="round"/>{}"##,
				text(72, 130, 24, GREY, &format!("{page}/{pages}"))
			),
			Tile::Window { target, name, on_screen, agent, lit } => {
				let asking = agent.as_ref().is_some_and(|a| a.status == Status::Question);
				let background = if *on_screen { "#24324f" } else { "#14161c" };
				let border = match (asking && *lit, *on_screen) {
					(true, _) => AMBER,
					(false, true) => "#6ea0ff",
					(false, false) => "#2b2f3a",
				};
				let mut body = format!(
					r#"<rect x="3" y="3" width="138" height="138" rx="16" fill="{background}" stroke="{border}" stroke-width="6"/>"#
				);
				match agent {
					Some(agent) => {
						body += &status_icon(agent.status, *lit);
						body += &label(name, 64, if agent.context.is_some() { 108 } else { 134 });
						if let Some(context) = agent.context {
							body += &context_bar(context);
						}
					}
					None => {
						body += &text(72, 36, 24, GREY, &fit(target, 24, 124.0));
						body += &label(name, 44, 132);
					}
				}
				body
			}
		};
		format!(
			r##"<svg xmlns="http://www.w3.org/2000/svg" width="{SIZE}" height="{SIZE}"><rect width="{SIZE}" height="{SIZE}" fill="#000"/>{body}</svg>"##
		)
	}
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

fn context_bar(context: Context) -> String {
	let ratio = (context.used as f64 / context.window.max(1) as f64).min(1.0);
	let color = match ratio {
		r if r >= 0.85 => RED,
		r if r >= 0.6 => AMBER,
		_ => GREEN,
	};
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
			lit: true,
		};
		let agent = |kind, status, used, window| {
			Some(Agent {
				kind,
				status,
				context: Some(Context { used, window }),
			})
		};
		let question = window("LSP status and BrowserMCP installation", false, agent(Kind::OpenCode, Status::Question, 24_150, 1_000_000));
		let mut dark = question.clone();
		if let Tile::Window { lit, .. } = &mut dark {
			*lit = false;
		}
		let tiles = [
			window("nvim", false, None),
			window("just", true, None),
			window("a <long> & odd name", false, None),
			window("PTD-M2 event link state duplication", false, agent(Kind::Claude, Status::Idle, 71_738, 1_000_000)),
			window("useFamiSearchParams hook usage", true, agent(Kind::Claude, Status::Running { subagents: 0 }, 640_000, 1_000_000)),
			window("Specify pass type details page", false, agent(Kind::Codex, Status::Running { subagents: 2 }, 230_000, 258_400)),
			window("Review Refi PR 683", false, agent(Kind::Agy, Status::Running { subagents: 12 }, 25_973, 512_000)),
			question,
			dark,
			window("fresh", false, Some(Agent { kind: Kind::Codex, status: Status::Idle, context: None })),
			Tile::More { page: 1, pages: 2 },
			Tile::Empty,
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
