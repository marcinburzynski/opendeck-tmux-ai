mod agents;
mod proc;
mod render;
mod tail;
mod tmux;

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use openaction::{Action, Instance, OpenActionResult, async_trait, register_action, run, visible_instances};

use agents::{Agent, Readers, Status};
use render::Tile;

/// How often state is read; also half a blink period.
const POLL: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, Debug, PartialEq)]
enum Press {
	Nothing,
	Select(u32),
	NextPage,
}

struct Key {
	tile: Tile,
	press: Press,
}

/// What each key currently shows, by instance ID.
static KEYS: LazyLock<Mutex<HashMap<String, Key>>> = LazyLock::new(Default::default);
static PAGE: AtomicUsize = AtomicUsize::new(0);

struct WindowAction;

#[async_trait]
impl Action for WindowAction {
	const UUID: &'static str = "me.burza.tmuxdeck.window";
	type Settings = HashMap<String, serde_json::Value>;

	async fn will_appear(&self, instance: &Instance, _: &Self::Settings) -> OpenActionResult<()> {
		// The host may have dropped our image: draw it again.
		KEYS.lock().unwrap().remove(&instance.instance_id);
		Ok(())
	}

	async fn key_down(&self, instance: &Instance, _: &Self::Settings) -> OpenActionResult<()> {
		let press = KEYS.lock().unwrap().get(&instance.instance_id).map_or(Press::Nothing, |key| key.press);
		match press {
			Press::Nothing => {}
			Press::NextPage => {
				PAGE.fetch_add(1, Ordering::Relaxed);
			}
			Press::Select(window) => {
				let selected = tokio::task::spawn_blocking(move || tmux::select_window(window)).await;
				if !selected.unwrap_or(false) {
					instance.show_alert().await?;
				}
			}
		}
		Ok(())
	}
}

struct WindowState {
	id: u32,
	target: String,
	name: String,
	on_screen: bool,
	agent: Option<Agent>,
}

/// Read tmux and all agents. Blocking.
fn poll(readers: &mut Readers) -> Vec<WindowState> {
	let windows = tmux::windows();
	let processes = proc::Processes::scan();
	let states = windows
		.into_iter()
		.map(|window| {
			let (agent, title) = readers.read(&window.panes, &processes).unzip();
			let pane = window.panes.iter().find(|p| p.active).or(window.panes.first());
			// tmux names windows after their command, which the logo already shows: until the chat has a title, the project says more.
			let project = pane.and_then(|p| p.path.rsplit('/').find(|part| !part.is_empty()));
			let name = match (title.flatten(), project) {
				(Some(title), _) => title,
				(None, Some(project)) if agents::Kind::from_command(&window.name).is_some() => project.into(),
				_ => window.name,
			};
			WindowState {
				id: window.id,
				target: format!("{}:{}", window.session, window.index),
				name,
				on_screen: window.on_screen,
				agent,
			}
		})
		.collect();
	readers.end_poll();
	states
}

/// Decide what `keys` keys show. With more windows than keys, the last key flips pages.
fn layout(windows: &[WindowState], keys: usize, page: usize, lit: bool) -> Vec<Key> {
	let paged = windows.len() > keys && keys > 1;
	let per_page = if paged { keys - 1 } else { keys.max(1) };
	let pages = if paged { windows.len().div_ceil(per_page) } else { 1 };
	let page = page % pages;
	let mut result: Vec<Key> = windows
		.iter()
		.skip(page * per_page)
		.take(per_page)
		.map(|w| Key {
			// `lit` only matters for questions; keep it constant elsewhere so that those keys are not redrawn.
			tile: Tile::Window {
				target: w.target.clone(),
				name: w.name.clone(),
				on_screen: w.on_screen,
				agent: w.agent.clone(),
				lit: lit && w.agent.as_ref().is_some_and(|a| a.status == Status::Question),
			},
			press: Press::Select(w.id),
		})
		.collect();
	result.resize_with(per_page, || Key { tile: Tile::Empty, press: Press::Nothing });
	if paged {
		result.push(Key {
			tile: Tile::More { page: page + 1, pages },
			press: Press::NextPage,
		});
	}
	result.truncate(keys);
	result
}

async fn refresh_forever() {
	let mut readers = Readers::default();
	let mut interval = tokio::time::interval(POLL);
	interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
	let mut lit = false;
	loop {
		interval.tick().await;
		lit = !lit;
		let mut instances = visible_instances(WindowAction::UUID).await;
		instances.retain(|i| i.coordinates.is_some() && !i.is_in_multi_action);
		if instances.is_empty() {
			continue;
		}
		instances.sort_by_key(|i| (i.device_id.clone(), i.coordinates.map(|c| (c.row, c.column))));

		let polled = tokio::task::spawn_blocking(move || (poll(&mut readers), readers)).await;
		let windows = match polled {
			Ok((windows, r)) => {
				readers = r;
				windows
			}
			Err(error) => {
				log::error!("Reading state failed: {error}");
				readers = Readers::default();
				continue;
			}
		};

		let keys = layout(&windows, instances.len(), PAGE.load(Ordering::Relaxed), lit);
		for (instance, key) in instances.iter().zip(keys) {
			let image = {
				let mut shown = KEYS.lock().unwrap();
				let same = shown.get(&instance.instance_id).is_some_and(|old| old.tile == key.tile);
				let image = (!same).then(|| key.tile.data_uri());
				shown.insert(instance.instance_id.clone(), key);
				image
			};
			if let Some(image) = image
				&& let Err(error) = instance.set_image(Some(image), None).await
			{
				log::error!("Setting image failed: {error}");
			}
		}
	}
}

#[tokio::main]
async fn main() -> OpenActionResult<()> {
	use simplelog::{ColorChoice, Config, LevelFilter, TermLogger, TerminalMode};
	let _ = TermLogger::init(LevelFilter::Info, Config::default(), TerminalMode::Stdout, ColorChoice::Never);

	// `tmuxdeck --dump` prints what the keys would show, for debugging.
	if std::env::args().any(|arg| arg == "--dump") {
		for w in poll(&mut Readers::default()) {
			println!("@{} {} {:?} on_screen={} {:?}", w.id, w.target, w.name, w.on_screen, w.agent);
		}
		return Ok(());
	}

	register_action(WindowAction).await;
	tokio::spawn(refresh_forever());
	run(std::env::args().collect()).await
}

#[cfg(test)]
mod tests {
	use super::*;

	fn windows(n: u32) -> Vec<WindowState> {
		(0..n)
			.map(|id| WindowState {
				id,
				target: String::new(),
				name: String::new(),
				on_screen: false,
				agent: None,
			})
			.collect()
	}

	fn presses(n: u32, keys: usize, page: usize) -> Vec<Press> {
		layout(&windows(n), keys, page, true).into_iter().map(|k| k.press).collect()
	}

	#[test]
	fn fills_keys_in_order_and_pages_when_full() {
		use Press::*;
		assert_eq!(presses(2, 3, 0), [Select(0), Select(1), Nothing]);
		assert_eq!(presses(3, 3, 0), [Select(0), Select(1), Select(2)]);
		assert_eq!(presses(4, 3, 0), [Select(0), Select(1), NextPage]);
		assert_eq!(presses(4, 3, 1), [Select(2), Select(3), NextPage]);
		assert_eq!(presses(4, 3, 2), presses(4, 3, 0));
		assert_eq!(presses(5, 3, 2), [Select(4), Nothing, NextPage]);
		assert_eq!(presses(0, 1, 5), [Nothing]);
		assert_eq!(presses(3, 1, 0), [Select(0)]);
	}
}
