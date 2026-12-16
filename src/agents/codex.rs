//! Codex keeps the rollout files of its thread and of the subagents it spawned open while they are in use.
//! Either the TUI does so itself, or a background daemon (`codex app-server`) that the threads of many TUIs run in.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::{Context, Reading, Status, home};
use crate::proc::{self, Processes};
use crate::tail::Tail;
use crate::tmux::Pane;

#[derive(Default)]
struct Rollout {
	tail: Tail,
	state: State,
	seen: bool,
}

#[derive(Default)]
struct State {
	has_meta: bool,
	is_subagent: bool,
	/// Thread that spawned this subagent.
	parent: Option<String>,
	running: bool,
	/// A question to the user that has not been answered yet.
	asked: bool,
	/// Call ID of a question that blocks the turn until its output arrives.
	blocking_call: Option<String>,
	context: Option<Context>,
}

#[derive(Default)]
pub struct Reader {
	rollouts: HashMap<PathBuf, Rollout>,
	index: Tail,
	/// Thread names by thread ID.
	names: HashMap<String, String>,
}

impl Reader {
	pub fn read(&mut self, pid: i32, pane: &Pane, processes: &Processes) -> Reading {
		self.read_names();
		let mut open = open_rollouts(pid);
		// File names start with their timestamp: the last one is the newest thread.
		let mut main = open.iter().rfind(|path| !self.state(path).is_subagent).cloned();
		if main.is_none() {
			open = processes
				.named("codex")
				.filter(|&other| other != pid && proc::args(other).iter().any(|arg| arg == "app-server"))
				.flat_map(open_rollouts)
				.collect();
			main = self.find_shown(pid, pane, &open);
		}
		let id = main.as_deref().and_then(thread_id).unwrap_or_default().to_string();
		let is_open = main.as_ref().is_some_and(|path| open.contains(path));
		let subagents = open
			.iter()
			.filter(|path| {
				let state = self.state(path);
				state.is_subagent && state.running && state.parent.as_ref().is_none_or(|parent| *parent == id)
			})
			.count();

		let default = State::default();
		let state = main.as_ref().map_or(&default, |path| self.state(path));
		let context = state.context;
		// Approval prompts are not written to the rollout, but Codex announces them in the terminal title.
		let status = if pane.title.contains("Action Required") || (is_open && state.asked) {
			Status::Question
		} else if is_open && (subagents > 0 || state.running) {
			Status::Running { subagents }
		} else {
			Status::Idle
		};
		Reading {
			status,
			context,
			title: self.names.get(&id).cloned().or_else(|| self.shown_name(pane)),
		}
	}

	/// Rollout of the thread that a TUI shows when it does not have the file open itself.
	fn find_shown(&mut self, pid: i32, pane: &Pane, open: &[PathBuf]) -> Option<PathBuf> {
		let name = self.shown_name(pane)?;
		let ids: Vec<String> = self.names.iter().filter(|(_, n)| **n == name).map(|(id, _)| id.clone()).collect();
		let is_open = |id: &&String| open.iter().any(|path| thread_id(path) == Some(id));
		let args = proc::args(pid);
		// Names are not unique. Rather show nothing than the state of another thread.
		let id = ids
			.iter()
			.find(|id| args.contains(id))
			.or_else(|| only(ids.iter().filter(is_open)))
			.or_else(|| only(ids.iter()))?;
		self.find_rollout(id)
	}

	/// The thread name in the terminal title, which looks like `<thread name> | <directory>`.
	fn shown_name(&self, pane: &Pane) -> Option<String> {
		self.names
			.values()
			.filter(|name| !name.is_empty() && pane.title.contains(&format!("{name} | ")))
			.max_by_key(|name| name.len())
			.cloned()
	}

	/// Path of a thread's rollout: `~/.codex/sessions/<year>/<month>/<day>/rollout-<timestamp>-<thread ID>.jsonl`
	fn find_rollout(&mut self, id: &str) -> Option<PathBuf> {
		if let Some(path) = self.rollouts.keys().find(|path| thread_id(path) == Some(id)) {
			return Some(path.clone());
		}
		let mut dirs = vec![home(".codex/sessions")];
		while let Some(dir) = dirs.pop() {
			for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
				let path = entry.path();
				if entry.file_type().is_ok_and(|t| t.is_dir()) {
					dirs.push(path);
				} else if thread_id(&path) == Some(id) {
					return Some(path);
				}
			}
		}
		None
	}

	/// Current state of a rollout, after reading what was added to it.
	fn state(&mut self, path: &Path) -> &State {
		let rollout = self.rollouts.entry(path.into()).or_default();
		rollout.seen = true;
		let state = &mut rollout.state;
		if !rollout.tail.read(path, |line| state.apply(line)) {
			*rollout = Rollout { seen: true, ..Default::default() };
		}
		&rollout.state
	}

	/// Renaming a thread appends another entry to the index, so the last one wins.
	fn read_names(&mut self) {
		let names = &mut self.names;
		let complete = self.index.read(&home(".codex/session_index.jsonl"), |line| {
			let Ok(entry) = serde_json::from_str::<Value>(line) else { return };
			if let (Some(id), Some(name)) = (entry["id"].as_str(), entry["thread_name"].as_str()) {
				names.insert(id.into(), name.into());
			}
		});
		if !complete {
			self.index = Tail::default();
		}
	}

	pub fn end_poll(&mut self) {
		self.rollouts.retain(|_, r| std::mem::take(&mut r.seen));
	}
}

/// The item of an iterator that has exactly one.
fn only<T>(mut items: impl Iterator<Item = T>) -> Option<T> {
	let first = items.next()?;
	items.next().is_none().then_some(first)
}

fn open_rollouts(pid: i32) -> Vec<PathBuf> {
	let mut files = proc::open_files(pid);
	files.retain(|path| thread_id(path).is_some());
	files
}

/// `rollout-<timestamp>-<thread ID>.jsonl`
fn thread_id(rollout: &Path) -> Option<&str> {
	let stem = rollout.file_name()?.to_str()?.strip_suffix(".jsonl")?;
	stem.strip_prefix("rollout-")?;
	stem.get(stem.len().checked_sub(36)?..)
}

impl State {
	fn apply(&mut self, line: &str) {
		const INTERESTING: [&str; 8] = [
			"\"session_meta\"",
			"\"task_started\"",
			"\"task_complete\"",
			"\"turn_aborted\"",
			"\"token_count\"",
			"\"UserMessage\"",
			"\"request_user_input",
			"\"function_call_output\"",
		];
		if !INTERESTING.iter().any(|key| line.contains(key)) {
			return;
		}
		let Ok(entry) = serde_json::from_str::<Value>(line) else { return };
		let payload = &entry["payload"];
		if entry["type"] == "session_meta" {
			// A subagent's rollout continues with a copy of its parent's, metadata included: only the first entry counts.
			if !std::mem::replace(&mut self.has_meta, true) {
				self.is_subagent = payload["source"]["subagent"].is_object() || payload["thread_source"] == "subagent";
				self.parent = payload["source"]["subagent"]["thread_spawn"]["parent_thread_id"].as_str().map(Into::into);
			}
			return;
		}
		match payload["type"].as_str().unwrap_or_default() {
			"task_started" => (self.running, self.asked) = (true, false),
			"task_complete" => self.running = false,
			"turn_aborted" => (self.running, self.asked) = (false, false),
			"item_completed" if payload["item"]["type"] == "UserMessage" => self.asked = false,
			"function_call" => match payload["name"].as_str() {
				Some("request_user_input") => {
					self.asked = true;
					self.blocking_call = payload["call_id"].as_str().map(Into::into);
				}
				Some("request_user_input_async") => self.asked = true,
				_ => {}
			},
			"function_call_output" if self.blocking_call.is_some() => {
				if payload["call_id"].as_str() == self.blocking_call.as_deref() {
					self.blocking_call = None;
					self.asked = false;
				}
			}
			"token_count" => {
				let info = &payload["info"];
				if let (Some(used), Some(window)) =
					(info["last_token_usage"]["total_tokens"].as_u64(), info["model_context_window"].as_u64())
				{
					self.context = Some(Context { used, window });
				}
			}
			_ => {}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn event(payload: &str) -> String {
		format!(r#"{{"type":"event_msg","payload":{payload}}}"#)
	}

	#[test]
	fn follows_a_turn_with_questions() {
		let mut s = State::default();
		s.apply(&event(r#"{"type":"task_started"}"#));
		assert!(s.running && !s.asked);
		s.apply(&event(r#"{"type":"function_call","name":"request_user_input","call_id":"a"}"#));
		assert!(s.asked);
		s.apply(&event(r#"{"type":"function_call_output","call_id":"other"}"#));
		assert!(s.asked);
		s.apply(&event(r#"{"type":"function_call_output","call_id":"a"}"#));
		assert!(!s.asked);
		s.apply(&event(r#"{"type":"function_call","name":"request_user_input_async","call_id":"b"}"#));
		s.apply(&event(r#"{"type":"function_call_output","call_id":"b"}"#));
		s.apply(&event(
			r#"{"type":"token_count","info":{"last_token_usage":{"total_tokens":9},"model_context_window":100}}"#,
		));
		s.apply(&event(r#"{"type":"task_complete"}"#));
		assert!(!s.running && s.asked);
		assert_eq!(s.context, Some(Context { used: 9, window: 100 }));
		s.apply(&event(r#"{"type":"task_started"}"#));
		assert!(!s.asked);
	}

	#[test]
	fn takes_thread_id_from_file_name() {
		let path = Path::new("/x/rollout-2026-12-16T09-20-13-01a27df0-0a3a-7da2-ba91-26985542874c.jsonl");
		assert_eq!(thread_id(path), Some("01a27df0-0a3a-7da2-ba91-26985542874c"));
		assert_eq!(thread_id(Path::new("/x/rollout-1.jsonl")), None);
	}

	#[test]
	fn recognises_subagents() {
		let mut s = State::default();
		s.apply(r#"{"type":"session_meta","payload":{"source":{"subagent":{"thread_spawn":{"parent_thread_id":"p"}}}}}"#);
		s.apply(r#"{"type":"session_meta","payload":{"source":"cli","thread_source":"user"}}"#);
		assert!(s.is_subagent);
		assert_eq!(s.parent.as_deref(), Some("p"));
	}
}
