mod agents;
mod nvim;
mod proc;
mod render;
mod sky;
mod tail;
mod tmux;
mod usage;

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::sync::Notify;
use tokio::task::JoinHandle;

use openaction::{Action, Instance, OpenActionResult, async_trait, register_action, run, visible_instances};

use agents::{Agent, Status};
use nvim::Nvim;
use render::Tile;
use usage::Usage;

/// How often keys are updated, which limits how smooth animations are.
const FRAME: Duration = Duration::from_millis(100);
/// How often state is read; also half a blink period.
const POLL: Duration = Duration::from_millis(500);
/// How long the set of visible keys must stay the same before it is drawn.
const SETTLE: Duration = Duration::from_millis(50);

#[derive(Clone, Copy, Debug, PartialEq)]
enum Press {
	Nothing,
	Select(u32),
	NextPage,
	/// Ask the agent for its usage.
	AskUsage,
	/// Show the next agents, and ask the one that the key then shows.
	NextAgents,
}

struct Key {
	tile: Tile,
	press: Press,
}

/// What each key currently shows, by instance ID.
static KEYS: LazyLock<Mutex<HashMap<String, Key>>> = LazyLock::new(Default::default);
static PAGE: AtomicUsize = AtomicUsize::new(0);
/// Like `PAGE`, for keys that show usage.
static USAGE_PAGE: AtomicUsize = AtomicUsize::new(0);
/// Keys for usage that were pressed, by instance ID. What they show then is asked again.
static ASK_USAGE: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Windows whose keys were pressed, oldest first. They are shown as selected before tmux reports it.
static SELECTIONS: Mutex<Vec<Selection>> = Mutex::new(Vec::new());
/// Draws the keys again without waiting for the next frame.
static REDRAW: Notify = Notify::const_new();

struct Selection {
	window: u32,
	/// When tmux had selected the window. State that was read from then on includes it.
	done: Option<Instant>,
}

struct WindowAction;
struct UsageAction;

#[async_trait]
impl Action for WindowAction {
	const UUID: &'static str = "me.burza.tmuxdeck.window";
	type Settings = HashMap<String, serde_json::Value>;

	async fn will_appear(&self, instance: &Instance, _: &Self::Settings) -> OpenActionResult<()> {
		forget(instance);
		Ok(())
	}

	async fn key_down(&self, instance: &Instance, _: &Self::Settings) -> OpenActionResult<()> {
		press(instance).await
	}
}

#[async_trait]
impl Action for UsageAction {
	const UUID: &'static str = "me.burza.tmuxdeck.usage";
	type Settings = HashMap<String, serde_json::Value>;

	async fn will_appear(&self, instance: &Instance, _: &Self::Settings) -> OpenActionResult<()> {
		forget(instance);
		Ok(())
	}

	async fn key_down(&self, instance: &Instance, _: &Self::Settings) -> OpenActionResult<()> {
		press(instance).await
	}
}

/// Draw a key again: the host may have dropped our image.
fn forget(instance: &Instance) {
	KEYS.lock().unwrap().remove(&instance.instance_id);
}

async fn press(instance: &Instance) -> OpenActionResult<()> {
	let press = KEYS.lock().unwrap().get(&instance.instance_id).map_or(Press::Nothing, |key| key.press);
	match press {
		Press::Nothing => {}
		Press::NextPage => {
			PAGE.fetch_add(1, Ordering::Relaxed);
		}
		Press::NextAgents => {
			USAGE_PAGE.fetch_add(1, Ordering::Relaxed);
			ASK_USAGE.lock().unwrap().push(instance.instance_id.clone());
		}
		Press::AskUsage => ASK_USAGE.lock().unwrap().push(instance.instance_id.clone()),
		Press::Select(window) => {
			SELECTIONS.lock().unwrap().push(Selection { window, done: None });
			REDRAW.notify_one();
			let selected = tokio::task::spawn_blocking(move || tmux::select_window(window)).await.unwrap_or(false);
			let is_this = |s: &Selection| s.window == window && s.done.is_none();
			if selected {
				if let Some(selection) = SELECTIONS.lock().unwrap().iter_mut().find(|s| is_this(s)) {
					selection.done = Some(Instant::now());
				}
			} else {
				SELECTIONS.lock().unwrap().retain(|s| !is_this(s));
				REDRAW.notify_one();
				instance.show_alert().await?;
			}
		}
	}
	Ok(())
}

struct WindowState {
	id: u32,
	session: String,
	target: String,
	name: String,
	on_screen: bool,
	agent: Option<Agent>,
	/// Only looked for in windows without an agent.
	nvim: Option<Nvim>,
}

#[derive(Default)]
struct Readers {
	agents: agents::Readers,
	nvim: nvim::Reader,
	processes: proc::Processes,
}

/// Read tmux and all agents. Blocking.
fn poll(readers: &mut Readers) -> Vec<WindowState> {
	let windows = tmux::windows();
	readers.processes.refresh();
	let states = windows
		.into_iter()
		.map(|window| {
			let (agent, title) = readers.agents.read(&window.panes, &readers.processes).unzip();
			let (nvim, branch) = match agent {
				Some(_) => (None, None),
				None => readers.nvim.read(&window.panes, &readers.processes).unzip(),
			};
			let pane = window.panes.iter().find(|p| p.active).or(window.panes.first());
			// tmux names windows after their command, which the logo already shows: without a chat title or branch, the project says more.
			let project = pane.and_then(|p| p.path.rsplit('/').find(|part| !part.is_empty()));
			let has_logo = agents::Kind::from_command(&window.name).is_some() || window.name == nvim::COMMAND;
			let name = match (title.flatten().or(branch.flatten()), project) {
				(Some(title), _) => title,
				(None, Some(project)) if has_logo => project.into(),
				_ => window.name,
			};
			WindowState {
				id: window.id,
				target: format!("{}:{}", window.session, window.index),
				session: window.session,
				name,
				on_screen: window.on_screen,
				agent,
				nvim,
			}
		})
		.collect();
	readers.agents.end_poll();
	readers.nvim.end_poll();
	states
}

/// Whether `window` is on screen once the windows in `selected` are, the last one of each session.
fn on_screen(window: &WindowState, windows: &[WindowState], selected: &[u32]) -> bool {
	let session = windows.iter().filter(|w| w.session == window.session);
	// Without a client, nothing in the session is on screen, whatever its current window is.
	if !session.clone().any(|w| w.on_screen) {
		return false;
	}
	match selected.iter().rev().find(|&&id| session.clone().any(|w| w.id == id)) {
		Some(&id) => window.id == id,
		None => window.on_screen,
	}
}

/// Decide what `keys` keys show; None for free keys. With more windows than keys, the last key flips pages.
fn layout(windows: &[WindowState], selected: &[u32], keys: usize, page: usize, lit: bool) -> Vec<Option<Key>> {
	let paged = windows.len() > keys && keys > 1;
	let per_page = if paged { keys - 1 } else { keys.max(1) };
	let pages = if paged { windows.len().div_ceil(per_page) } else { 1 };
	let page = page % pages;
	let mut result: Vec<Option<Key>> = windows
		.iter()
		.skip(page * per_page)
		.take(per_page)
		.map(|w| Some(Key {
			// `lit` only matters for questions; keep it constant elsewhere so that those keys are not redrawn.
			tile: Tile::Window {
				target: w.target.clone(),
				name: w.name.clone(),
				on_screen: on_screen(w, windows, selected),
				agent: w.agent.clone(),
				nvim: w.nvim.clone(),
				lit: lit && w.agent.as_ref().is_some_and(|a| a.status == Status::Question),
			},
			press: Press::Select(w.id),
		}))
		.collect();
	result.resize_with(per_page, || None);
	if paged {
		result.push(Some(Key {
			tile: Tile::More { page: page + 1, pages },
			press: Press::NextPage,
		}));
	}
	result.truncate(keys);
	result
}

/// Decide what `keys` keys for usage show: an agent each. With more agents than keys, every key flips to the next ones.
fn layout_usage(usages: &[Usage], keys: usize, page: usize) -> Vec<Option<Key>> {
	let paged = usages.len() > keys;
	(0..keys)
		.map(|i| {
			let usage = if paged { &usages[(page * keys + i) % usages.len()] } else { usages.get(i)? };
			Some(Key {
				tile: Tile::Usage(usage.clone()),
				press: if paged { Press::NextAgents } else { Press::AskUsage },
			})
		})
		.collect()
}

/// The keys we can draw on, in reading order.
async fn visible_keys() -> Vec<Arc<Instance>> {
	let mut instances = visible_instances(WindowAction::UUID).await;
	instances.extend(visible_instances(UsageAction::UUID).await);
	instances.retain(|i| i.coordinates.is_some() && !i.is_in_multi_action);
	instances.sort_by_key(|i| (i.device_id.clone(), i.coordinates.map(|c| (c.row, c.column))));
	instances
}

fn ids(instances: &[Arc<Instance>]) -> Vec<String> {
	instances.iter().map(|i| i.instance_id.clone()).collect()
}

async fn refresh_forever() {
	let seed = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |time| time.as_nanos() as u64);
	let started = Instant::now();
	let mut windows: Option<Vec<WindowState>> = None;
	let mut readers = Some(Readers::default());
	let mut polling: Option<JoinHandle<(Vec<WindowState>, Readers)>> = None;
	let mut polled_at: Option<Instant> = None;
	let mut usage = usage::Monitor::new();
	let mut sky_time = 0.0;
	let mut drawn: Vec<String> = Vec::new();
	let mut interval = tokio::time::interval(FRAME);
	interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
	loop {
		let next_frame = tokio::select! {
			_ = interval.tick() => true,
			_ = REDRAW.notified() => false,
		};
		let mut instances = visible_keys().await;
		// The host adds and removes keys one by one when it switches profiles. The layout depends on how many there are,
		// so wait for the last one. This matters for keys on their way out too: the host keeps their images for next time.
		while ids(&instances) != drawn {
			drawn = ids(&instances);
			tokio::time::sleep(SETTLE).await;
			instances = visible_keys().await;
		}
		let (usage_keys, window_keys): (Vec<_>, Vec<_>) =
			instances.into_iter().partition(|instance| instance.action_uuid == UsageAction::UUID);

		let mut usage_layout = Vec::new();
		if !usage_keys.is_empty() {
			let lay_out = |usages: &[Usage]| layout_usage(usages, usage_keys.len(), USAGE_PAGE.load(Ordering::Relaxed));
			let pressed = std::mem::take(&mut *ASK_USAGE.lock().unwrap());
			for (instance, key) in usage_keys.iter().zip(lay_out(&usage.usages())) {
				if pressed.contains(&instance.instance_id)
					&& let Some(Key { tile: Tile::Usage(shown), .. }) = key
				{
					usage.ask(shown.kind);
				}
			}
			usage.update().await;
			usage_layout = lay_out(&usage.usages());
		}

		if window_keys.is_empty() {
			// What we know gets old while nothing is visible: read it again before drawing the next time.
			windows = None;
			if let Some(handle) = polling.take() {
				readers = handle.await.ok().map(|(_, readers)| readers);
			}
			polled_at = None;
		} else {
			// Read state in the background, so that a slow read does not hold up animations.
			if polling.is_none() && polled_at.is_none_or(|at| at.elapsed() >= POLL) {
				let mut readers = readers.take().unwrap_or_default();
				polled_at = Some(Instant::now());
				polling = Some(tokio::task::spawn_blocking(move || (poll(&mut readers), readers)));
			}
			// Only the first read is worth waiting for: until then there is nothing to show.
			if (windows.is_none() || polling.as_ref().is_some_and(|p| p.is_finished()))
				&& let Some(handle) = polling.take()
			{
				match handle.await {
					Ok((w, r)) => {
						(windows, readers) = (Some(w), Some(r));
						// Keep selections that this may have been read too early for.
						SELECTIONS.lock().unwrap().retain(|s| s.done.is_none_or(|done| polled_at.is_none_or(|at| at < done)));
					}
					Err(error) => log::error!("Reading state failed: {error}"),
				}
			}
			if windows.is_none() {
				continue;
			}
		}

		let windows = windows.as_deref().unwrap_or_default();
		let lit = (started.elapsed().as_millis() / POLL.as_millis()).is_multiple_of(2);
		let selected: Vec<u32> = SELECTIONS.lock().unwrap().iter().map(|s| s.window).collect();
		let mut keys = layout(windows, &selected, window_keys.len(), PAGE.load(Ordering::Relaxed), lit);
		keys.extend(usage_layout);
		let instances = [window_keys, usage_keys].concat();

		// The sky stands still while a question is open, so that only the question moves.
		let question = windows.iter().any(|w| w.agent.as_ref().is_some_and(|a| a.status == Status::Question));
		if next_frame && (!question || sky::has_meteor(seed, sky_time)) {
			sky_time += FRAME.as_secs_f32();
		}
		let position = |instance: &Instance| instance.coordinates.map_or((0, 0), |c| (c.column.into(), c.row.into()));
		let free: Vec<sky::Position> =
			instances.iter().zip(&keys).filter(|(_, key)| key.is_none()).map(|(i, _)| position(i)).collect();

		for (instance, key) in instances.iter().zip(keys) {
			let key = key.unwrap_or_else(|| Key {
				tile: Tile::Sky(sky::Frame::new(seed, position(instance), sky_time, &free)),
				press: Press::Nothing,
			});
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
	// `tmuxdeck --status-line <agent> [command...]` is what agents run to draw their status line.
	let args: Vec<String> = std::env::args().skip(1).collect();
	if let [flag, agent, command @ ..] = &args[..]
		&& flag == "--status-line"
	{
		std::process::exit(usage::status_line(agent, command));
	}

	use simplelog::{ColorChoice, Config, LevelFilter, TermLogger, TerminalMode};
	let _ = TermLogger::init(LevelFilter::Info, Config::default(), TerminalMode::Stdout, ColorChoice::Never);

	// `tmuxdeck --dump` prints what the keys would show, for debugging.
	if std::env::args().any(|arg| arg == "--dump") {
		for w in poll(&mut Readers::default()) {
			println!("@{} {} {:?} on_screen={} {:?} {:?}", w.id, w.target, w.name, w.on_screen, w.agent, w.nvim);
		}
		usage::dump();
		return Ok(());
	}

	register_action(WindowAction).await;
	register_action(UsageAction).await;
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
				session: String::new(),
				target: String::new(),
				name: String::new(),
				on_screen: false,
				agent: None,
				nvim: None,
			})
			.collect()
	}

	fn presses(n: u32, keys: usize, page: usize) -> Vec<Press> {
		layout(&windows(n), &[], keys, page, true).into_iter().map(|k| k.map_or(Press::Nothing, |k| k.press)).collect()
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

	#[test]
	fn shows_selected_windows_before_tmux_does() {
		// Windows 0 to 2 are in a session with a client, 3 and 4 in another one, 5 and 6 in one without.
		let mut windows = windows(7);
		for (window, session) in windows.iter_mut().zip(["a", "a", "a", "b", "b", "c", "c"]) {
			window.session = session.into();
			window.on_screen = [0, 3].contains(&window.id);
		}
		let shown = |selected: &[u32]| -> Vec<u32> {
			windows.iter().filter(|w| on_screen(w, &windows, selected)).map(|w| w.id).collect()
		};
		assert_eq!(shown(&[]), [0, 3]);
		assert_eq!(shown(&[1]), [1, 3]);
		assert_eq!(shown(&[1, 2]), [2, 3]);
		assert_eq!(shown(&[1, 4, 0]), [0, 4]);
		assert_eq!(shown(&[6]), [0, 3]);
		// Closed in the meantime.
		assert_eq!(shown(&[9]), [0, 3]);
	}

	#[test]
	fn shows_every_agent_once_or_in_turn() {
		let usages: Vec<Usage> =
			agents::Kind::ALL.into_iter().map(|kind| Usage { kind, state: usage::State::Unknown }).collect();
		let shown = |keys, page| -> Vec<Option<agents::Kind>> {
			let kind = |key: Key| match key.tile {
				Tile::Usage(usage) => usage.kind,
				_ => unreachable!(),
			};
			layout_usage(&usages, keys, page).into_iter().map(|key| key.map(kind)).collect()
		};
		use agents::Kind::*;
		assert_eq!(shown(1, 5), [Some(Codex)]);
		assert_eq!(shown(3, 1), [Some(Agy), Some(Claude), Some(Codex)]);
		assert_eq!(shown(5, 1), [Some(Claude), Some(Codex), Some(OpenCode), Some(Agy), None]);
		assert!(layout_usage(&[], 2, 1).iter().all(Option::is_none));
	}
}
