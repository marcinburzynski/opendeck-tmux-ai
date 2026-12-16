//! Thin wrapper around the tmux CLI.

use std::process::Command;

const SEP: &str = "<|>";

#[derive(Clone, Debug)]
pub struct Pane {
	pub id: String,
	pub pid: i32,
	pub active: bool,
	pub title: String,
	pub path: String,
}

#[derive(Clone, Debug)]
pub struct Window {
	/// Numeric part of tmux's `@N` window ID. tmux hands these out in creation order and never reuses them.
	pub id: u32,
	pub session: String,
	pub index: String,
	pub name: String,
	/// The current window of a session that has a client attached.
	pub on_screen: bool,
	pub panes: Vec<Pane>,
}

fn tmux(args: &[&str]) -> Option<String> {
	let mut cmd = Command::new("tmux");
	cmd.arg("-u");
	// Lets tests point the plugin at a separate tmux server.
	if let Ok(socket) = std::env::var("TMUXDECK_SOCKET") {
		cmd.args(["-L", &socket]);
	}
	let out = cmd.args(args).output().ok()?;
	out.status
		.success()
		.then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// All windows on the server, oldest first. Empty when no server is running.
pub fn windows() -> Vec<Window> {
	let format = [
		"#{window_id}",
		"#{session_name}",
		"#{window_index}",
		"#{window_name}",
		"#{window_active}",
		"#{session_attached}",
		"#{pane_id}",
		"#{pane_pid}",
		"#{pane_active}",
		"#{pane_current_path}",
		"#{pane_title}",
	]
	.join(SEP);
	parse_windows(&tmux(&["list-panes", "-a", "-F", &format]).unwrap_or_default())
}

fn parse_windows(output: &str) -> Vec<Window> {
	let mut windows: Vec<Window> = Vec::new();
	for line in output.lines() {
		let f: Vec<&str> = line.splitn(11, SEP).collect();
		let [id, session, index, name, active, attached, pane_id, pid, pane_active, path, title] = f[..] else {
			continue;
		};
		let (Ok(id), Ok(pid)) = (id.trim_start_matches('@').parse(), pid.parse()) else {
			continue;
		};
		let pane = Pane {
			id: pane_id.into(),
			pid,
			active: pane_active == "1",
			title: title.into(),
			path: path.into(),
		};
		// A window linked into several sessions is listed once per session; keep the first.
		match windows.iter_mut().find(|w| w.id == id) {
			Some(w) if w.session == session => w.panes.push(pane),
			Some(_) => {}
			None => windows.push(Window {
				id,
				session: session.into(),
				index: index.into(),
				name: name.into(),
				on_screen: active == "1" && attached != "0",
				panes: vec![pane],
			}),
		}
	}
	windows.sort_by_key(|w| w.id);
	windows
}

/// Make `window` the current window of the session that holds it.
pub fn select_window(window: u32) -> bool {
	tmux(&["select-window", "-t", &format!("@{window}")]).is_some()
}

/// Text currently visible in a pane.
pub fn capture(pane: &str) -> String {
	tmux(&["capture-pane", "-p", "-t", pane]).unwrap_or_default()
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn groups_panes_and_orders_by_creation() {
		let out = "@12<|>1<|>0<|>new<|>1<|>1<|>%9<|>10<|>1<|>/a<|>t\n\
			@3<|>0<|>1<|>old | x<|>0<|>1<|>%1<|>11<|>0<|>/b<|>\n\
			@3<|>0<|>1<|>old | x<|>0<|>1<|>%2<|>12<|>1<|>/c<|>a<|>b\n";
		let w = parse_windows(out);
		assert_eq!(w.iter().map(|w| w.id).collect::<Vec<_>>(), [3, 12]);
		assert_eq!(w[0].name, "old | x");
		assert_eq!(w[0].panes.len(), 2);
		assert_eq!(w[0].panes[1].title, "a<|>b");
		assert!(!w[0].on_screen && w[1].on_screen);
	}
}
