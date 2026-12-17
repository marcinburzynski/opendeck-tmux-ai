//! Claude Code: `~/.claude/sessions/<pid>.json` has the live status, the session transcript has token usage.
//! Shell commands are child processes that write to `<task ID>.output`; the transcript has the IDs of those in the background.
//! A terminal can also show a background session, which runs in another process and has a session file of its own.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use serde_json::Value;

use super::{Context, Reading, Status, home};
use crate::proc::{self, Processes};
use crate::tail::Tail;
use crate::tmux::Pane;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Session {
	#[serde(default)]
	pid: i32,
	session_id: String,
	#[serde(default)]
	started_at: u64,
	#[serde(default)]
	status: String,
	name: Option<String>,
	name_source: Option<String>,
	/// Set on background sessions.
	job_id: Option<String>,
	/// Background session that this one made way for in its terminal.
	parked_job_id: Option<String>,
}

#[derive(Default)]
struct Transcript {
	path: PathBuf,
	tail: Tail,
	used: u64,
	model: String,
	/// Task IDs of commands that were started in or moved to the background.
	background: HashSet<String>,
	seen: bool,
}

#[derive(Default)]
pub struct Reader {
	transcripts: HashMap<String, Transcript>,
	/// Task IDs of background commands that are running. They can outlive the transcript that mentions them.
	shells: HashSet<String>,
	/// The same, as far as they were seen since the last poll.
	seen_shells: HashSet<String>,
}

impl Reader {
	pub fn read(&mut self, pid: i32, pane: &Pane, processes: &Processes) -> Reading {
		let Some(mut session) = read_session(&home(&format!(".claude/sessions/{pid}.json"))) else {
			return Reading::default();
		};
		if let Some(job) = session.parked_job_id.take() {
			match shown_job(background_sessions(), &job, &pane.title).or_else(|| stopped_job(&job)) {
				Some(shown) => session = shown,
				// The parked session is not what the terminal shows.
				None => return Reading::default(),
			}
		}
		let transcript = self.transcript(&session.session_id);
		let status = match session.status.as_str() {
			// "shell" is idle with commands in the background.
			"idle" | "shell" => Status::Idle,
			"waiting" => Status::Question,
			"busy" => Status::Running {
				subagents: transcript
					.as_ref()
					.map(|t| running_subagents(&t.path.with_extension("").join("subagents"), session.started_at))
					.unwrap_or(0),
			},
			_ => Status::Unknown,
		};
		let context = transcript.filter(|t| t.used > 0).map(|t| Context {
			used: t.used,
			window: context_window(&t.model, t.used),
		});
		let in_background = transcript.map(|t| t.background.clone()).unwrap_or_default();
		let shells: Vec<String> = processes
			.children(session.pid)
			.iter()
			.filter_map(|&child| task_id(&proc::stdout(child)?))
			// Nothing runs in the foreground of an idle session.
			.filter(|id| status == Status::Idle || in_background.contains(id) || self.shells.contains(id))
			.collect();
		self.seen_shells.extend(shells.iter().cloned());
		Reading {
			status,
			context,
			shells: shells.len(),
			// A derived name is only a placeholder made from the directory.
			title: session.name.filter(|_| session.name_source.as_deref() != Some("derived")),
		}
	}

	fn transcript(&mut self, session: &str) -> Option<&Transcript> {
		if !self.transcripts.contains_key(session) {
			// The directory is named after the project, which the session can move away from: look in all of them.
			let name = format!("{session}.jsonl");
			let path = fs::read_dir(home(".claude/projects"))
				.ok()?
				.flatten()
				.map(|dir| dir.path().join(&name))
				.find(|path| path.exists())?;
			let transcript = Transcript { path, ..Default::default() };
			self.transcripts.insert(session.into(), transcript);
		}
		let t = self.transcripts.get_mut(session)?;
		t.seen = true;
		let (used, model, background) = (&mut t.used, &mut t.model, &mut t.background);
		let parse = |line: &str| {
			parse_line(line, used, model);
			background.extend(background_task(line));
		};
		if !t.tail.read(&t.path, parse) {
			*t = Transcript { path: std::mem::take(&mut t.path), seen: true, ..Default::default() };
		}
		Some(t)
	}

	pub fn end_poll(&mut self) {
		self.transcripts.retain(|_, t| std::mem::take(&mut t.seen));
		self.shells = std::mem::take(&mut self.seen_shells);
	}
}

fn read_session(path: &Path) -> Option<Session> {
	serde_json::from_slice(&fs::read(path).ok()?).ok()
}

/// Background sessions whose process is alive.
fn background_sessions() -> Vec<Session> {
	fs::read_dir(home(".claude/sessions"))
		.into_iter()
		.flatten()
		.flatten()
		.map(|entry| entry.path())
		.filter(|path| path.extension().is_some_and(|extension| extension == "json"))
		.filter_map(|path| read_session(&path))
		.filter(|s| s.job_id.is_some() && Path::new(&format!("/proc/{}", s.pid)).exists())
		.collect()
}

/// The background session in a terminal: the one named in the terminal title, as the user may have moved on to another
/// one since the terminal's own session was parked for `job`. Otherwise `job` itself.
fn shown_job(mut sessions: Vec<Session>, job: &str, title: &str) -> Option<Session> {
	// The title is the session's name after a status symbol.
	let plain = |text: &str| text.trim_start_matches(|c: char| !c.is_alphanumeric()).trim_end().to_string();
	let title = plain(title);
	let is_job = |s: &Session| s.job_id.as_deref() == Some(job);
	let is_named = |s: &Session| !title.is_empty() && s.name.as_deref().is_some_and(|name| plain(name) == title);
	let index = sessions
		.iter()
		.position(|s| is_job(s) && is_named(s))
		.or_else(|| sessions.iter().position(is_named))
		.or_else(|| sessions.iter().position(is_job))?;
	Some(sessions.swap_remove(index))
}

/// A background session whose process has ended, which happens some time after it has finished its work.
fn stopped_job(job: &str) -> Option<Session> {
	let session = read_session(&home(&format!(".claude/jobs/{job}/state.json")))?;
	Some(Session { status: "idle".into(), ..session })
}

/// `<temporary directory>/tasks/<task ID>.output`
fn task_id(output: &Path) -> Option<String> {
	let is_task = output.extension()? == "output" && output.parent()?.file_name()? == "tasks";
	is_task.then(|| output.file_stem()?.to_str().map(Into::into))?
}

/// Task ID in the result of a command that was started in or moved to the background.
fn background_task(line: &str) -> Option<String> {
	if !line.contains("\"backgroundTaskId\"") {
		return None;
	}
	let entry: Value = serde_json::from_str(line).ok()?;
	entry["toolUseResult"]["backgroundTaskId"].as_str().map(Into::into)
}

fn parse_line(line: &str, used: &mut u64, model: &mut String) {
	if !line.contains("\"usage\"") && !line.contains("\"compact_boundary\"") {
		return;
	}
	let Ok(entry) = serde_json::from_str::<Value>(line) else { return };
	if entry["isSidechain"] == true {
		return;
	}
	if entry["type"] == "system" && entry["subtype"] == "compact_boundary" {
		*used = entry["compactMetadata"]["postTokens"].as_u64().unwrap_or(0);
	} else if entry["type"] == "assistant" && entry["message"]["model"] != "<synthetic>" {
		let usage = &entry["message"]["usage"];
		let total: u64 = ["input_tokens", "cache_read_input_tokens", "cache_creation_input_tokens"]
			.iter()
			.filter_map(|key| usage[key].as_u64())
			.sum();
		if total > 0 {
			*used = total;
			*model = entry["message"]["model"].as_str().unwrap_or_default().into();
		}
	}
}

/// Claude Code does not record the window size, so derive it from the model.
/// https://platform.claude.com/docs/en/build-with-claude/context-windows
fn context_window(model: &str, used: u64) -> u64 {
	const ONE_MILLION: [&str; 8] = [
		"claude-fable-5",
		"claude-mythos",
		"claude-opus-5",
		"claude-opus-4-8",
		"claude-opus-4-7",
		"claude-opus-4-6",
		"claude-sonnet-5",
		"claude-sonnet-4-6",
	];
	let large = model.contains("[1m]")
		|| model.contains("claude-haiku-5")
		|| ONE_MILLION.iter().any(|prefix| model.contains(prefix));
	if large || used > 200_000 { 1_000_000 } else { 200_000 }
}

/// Subagents that this run of the session started and that have not finished.
fn running_subagents(dir: &Path, started_at: u64) -> usize {
	let started = UNIX_EPOCH + Duration::from_millis(started_at);
	let mut count = 0;
	let mut dirs = vec![dir.to_path_buf()];
	while let Some(current) = dirs.pop() {
		for entry in fs::read_dir(&current).into_iter().flatten().flatten() {
			let path = entry.path();
			if path.is_dir() {
				dirs.push(path);
				continue;
			}
			let Some(stem) = path.to_str().and_then(|p| p.strip_suffix(".meta.json")) else {
				continue;
			};
			if modified(&path).is_none_or(|time| time < started) {
				continue;
			}
			let Some(meta) = fs::read(&path).ok().and_then(|json| serde_json::from_slice::<Value>(&json).ok()) else {
				continue;
			};
			if meta["finished"] == true || meta["stoppedByUser"] == true {
				continue;
			}
			// Workflow agents are never marked as finished, so go by whether they still write their transcript.
			let active = meta["inWorkflowRun"].is_null()
				|| modified(Path::new(&format!("{stem}.jsonl")))
					.and_then(|time| SystemTime::now().duration_since(time).ok())
					.is_some_and(|age| age < Duration::from_secs(60));
			count += usize::from(active);
		}
	}
	count
}

fn modified(path: &Path) -> Option<SystemTime> {
	fs::metadata(path).ok()?.modified().ok()
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn tracks_usage_of_the_main_thread() {
		let (mut used, mut model) = (0, String::new());
		let mut feed = |line: &str| {
			parse_line(line, &mut used, &mut model);
			used
		};
		let usage = r#""usage":{"input_tokens":2,"cache_read_input_tokens":90,"cache_creation_input_tokens":8,"output_tokens":5}"#;
		assert_eq!(feed(&format!(r#"{{"type":"assistant","message":{{"model":"claude-opus-5-5",{usage}}}}}"#)), 100);
		assert_eq!(
			feed(r#"{"type":"assistant","isSidechain":true,"message":{"model":"m","usage":{"input_tokens":7}}}"#),
			100
		);
		assert_eq!(feed(r#"{"type":"system","subtype":"compact_boundary","compactMetadata":{"postTokens":30}}"#), 30);
	}

	#[test]
	fn recognises_background_commands() {
		let result = r#"{"type":"user","toolUseResult":{"stdout":"","backgroundTaskId":"b1"}}"#;
		assert_eq!(background_task(result).as_deref(), Some("b1"));
		// A file that the agent has read.
		assert_eq!(background_task(r#"{"toolUseResult":{"stdout":"{\"backgroundTaskId\":\"b1\"}"}}"#), None);
		assert_eq!(task_id(Path::new("/tmp/claude-1/-x/s/tasks/b1.output")).as_deref(), Some("b1"));
		assert_eq!(task_id(Path::new("/x/b1.output")), None);
		assert_eq!(task_id(Path::new("socket:[1]")), None);
	}

	#[test]
	fn finds_the_background_session_in_a_terminal() {
		let sessions = || {
			[("a", "Fix bug"), ("b", "Add tile"), ("c", "Add tile"), ("d", "d")]
				.map(|(id, name)| {
					let json = format!(r#"{{"sessionId":"{id}","jobId":"{id}","name":"{name}"}}"#);
					serde_json::from_str::<Session>(&json).unwrap()
				})
				.into()
		};
		let shown = |job, title| shown_job(sessions(), job, title).map(|s| s.session_id);
		assert_eq!(shown("a", "✳ Fix bug").as_deref(), Some("a"));
		assert_eq!(shown("c", "⠂ Add tile").as_deref(), Some("c"));
		// Moved on to another session.
		assert_eq!(shown("c", "✳ Fix bug").as_deref(), Some("a"));
		// No name in the title yet.
		assert_eq!(shown("d", "✳ Claude Code").as_deref(), Some("d"));
		assert_eq!(shown("d", "").as_deref(), Some("d"));
		assert_eq!(shown("gone", "✳ Claude Code"), None);
	}

	#[test]
	fn knows_context_windows() {
		assert_eq!(context_window("claude-opus-5-5", 1), 1_000_000);
		assert_eq!(context_window("claude-haiku-5-5", 1), 1_000_000);
		assert_eq!(context_window("claude-haiku-4-5", 1), 200_000);
		assert_eq!(context_window("claude-opus-4-5", 1), 200_000);
	}
}
