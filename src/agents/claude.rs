//! Claude Code: `~/.claude/sessions/<pid>.json` has the live status, the session transcript has token usage.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use serde_json::Value;

use super::{Context, Reading, Status, home};
use crate::tail::Tail;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Session {
	session_id: String,
	#[serde(default)]
	started_at: u64,
	#[serde(default)]
	status: String,
	name: Option<String>,
	name_source: Option<String>,
}

#[derive(Default)]
struct Transcript {
	path: PathBuf,
	tail: Tail,
	used: u64,
	model: String,
	seen: bool,
}

#[derive(Default)]
pub struct Reader {
	transcripts: HashMap<String, Transcript>,
}

impl Reader {
	pub fn read(&mut self, pid: i32) -> Reading {
		let Some(session) = fs::read(home(&format!(".claude/sessions/{pid}.json")))
			.ok()
			.and_then(|json| serde_json::from_slice::<Session>(&json).ok())
		else {
			return Reading::default();
		};
		let transcript = self.transcript(&session.session_id);
		let status = match session.status.as_str() {
			"idle" => Status::Idle,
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
		Reading {
			status,
			context,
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
		let (used, model) = (&mut t.used, &mut t.model);
		if !t.tail.read(&t.path, |line| parse_line(line, used, model)) {
			*t = Transcript { path: std::mem::take(&mut t.path), seen: true, ..Default::default() };
		}
		Some(t)
	}

	pub fn end_poll(&mut self) {
		self.transcripts.retain(|_, t| std::mem::take(&mut t.seen));
	}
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
	fn knows_context_windows() {
		assert_eq!(context_window("claude-opus-5-5", 1), 1_000_000);
		assert_eq!(context_window("claude-haiku-5-5", 1), 1_000_000);
		assert_eq!(context_window("claude-haiku-4-5", 1), 200_000);
		assert_eq!(context_window("claude-opus-4-5", 1), 200_000);
	}
}
