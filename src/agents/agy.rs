//! Antigravity CLI: one SQLite database per conversation, with protobuf blobs inside.
//! The process holds a lock file named after its conversation, and keeps the databases of working subagents open.

use std::path::Path;

use rusqlite::OptionalExtension;
use serde_json::Value;

use super::{Context, Reading, Status, home, open_db};
use crate::proc::{self, Processes};

/// `CORTEX_STEP_STATUS_WAITING`: the step needs an answer or a permission.
const STEP_WAITING: i64 = 9;
/// Step type of a response of the model.
const STEP_RESPONSE: i64 = 15;

pub fn read(pid: i32, processes: &Processes) -> Reading {
	let root = home(".gemini/antigravity-cli");
	let files = proc::open_files(pid);
	let ids = |dir: &str, extension: &str| -> Vec<String> {
		files
			.iter()
			.filter(|p| p.parent() == Some(&root.join(dir)) && p.extension().is_some_and(|e| e == extension))
			.filter_map(|p| Some(p.file_stem()?.to_str()?.to_string()))
			.collect()
	};
	// There is no conversation until the first prompt.
	let Some(main) = ids("presence", "lock").pop() else {
		return Reading { status: Status::Idle, ..Default::default() };
	};
	let open = ids("conversations", "db");
	let database = |id: &str| root.join("conversations").join(format!("{id}.db"));

	let summary = summary(&root.join("conversation_summaries.db"), &main);
	let subagents = open.iter().filter(|id| **id != main).count();
	let commands = processes.with_env(pid, "ANTIGRAVITY_CONVERSATION_ID", &main);
	let activity = summary.as_ref().map(|(activity, _)| *activity);
	let shells = match activity {
		_ if commands.is_empty() => 0,
		// Between turns, nothing runs in the foreground.
		Some(Activity::Idle | Activity::Background) => commands.len(),
		_ => {
			// Once the model has responded again, it is no longer waiting for the commands from before.
			let response = last_response(&database(&main)).unwrap_or(-1);
			commands.iter().filter(|&&command| step(command).is_some_and(|step| step < response)).count()
		}
	};
	let running = subagents > 0
		|| match activity {
			Some(Activity::Idle) => false,
			Some(Activity::Background) => shells == 0,
			Some(Activity::Running) => true,
			None => open.contains(&main),
		};
	let status = if !running {
		Status::Idle
	} else if open.iter().any(|id| last_step_status(&database(id)) == Some(STEP_WAITING)) {
		Status::Question
	} else {
		Status::Running { subagents }
	};
	Reading {
		status,
		context: context(&database(&main)),
		shells,
		title: summary.map(|(_, title)| title),
	}
}

#[derive(Clone, Copy)]
enum Activity {
	Idle,
	/// Between turns, but something that it started is still running.
	Background,
	Running,
}

/// What a conversation is doing, and its title.
fn summary(summaries: &Path, conversation: &str) -> Option<(Activity, String)> {
	open_db(summaries)?
		.query_row(
			"select status != 'CASCADE_RUN_STATUS_IDLE', not_fully_idle, title
			 from conversation_summaries where conversation_id = ?1",
			[conversation],
			|row| {
				let activity = match (row.get(0)?, row.get(1)?) {
					(true, _) => Activity::Running,
					(false, true) => Activity::Background,
					(false, false) => Activity::Idle,
				};
				Ok((activity, row.get(2)?))
			},
		)
		.optional()
		.ok()?
}

fn last_step_status(conversation: &Path) -> Option<i64> {
	open_db(conversation)?
		.query_row("select status from steps order by idx desc limit 1", [], |row| row.get(0))
		.ok()
}

/// Index of the last step in which the model responded.
fn last_response(conversation: &Path) -> Option<i64> {
	open_db(conversation)?
		.query_row("select max(idx) from steps where step_type = ?1", [STEP_RESPONSE], |row| row.get(0))
		.ok()
}

/// Index of the step that started a command.
fn step(command: i32) -> Option<i64> {
	let metadata = proc::env(command, "ANTIGRAVITY_SOURCE_METADATA")?;
	serde_json::from_str::<Value>(&metadata).ok()?["stepIndex"].as_i64()
}

fn context(conversation: &Path) -> Option<Context> {
	let db = open_db(conversation)?;
	// The newest entry may belong to a response that is still being generated and have no usage yet.
	let mut statement = db.prepare("select data from gen_metadata order by idx desc limit 5").ok()?;
	let rows = statement.query_map([], |row| row.get::<_, Vec<u8>>(0)).ok()?;
	rows.flatten().find_map(|data| parse_context(&data))
}

fn parse_context(data: &[u8]) -> Option<Context> {
	let usage = message(message(message(data, 1)?, 9)?, 10)?;
	Some(Context {
		used: varint_field(usage, 1)?,
		window: varint_field(usage, 4)?,
	})
}

enum Field<'a> {
	Varint(u64),
	Bytes(&'a [u8]),
}

fn message(data: &[u8], number: u64) -> Option<&[u8]> {
	match field(data, number)? {
		Field::Bytes(bytes) => Some(bytes),
		Field::Varint(_) => None,
	}
}

fn varint_field(data: &[u8], number: u64) -> Option<u64> {
	match field(data, number)? {
		Field::Varint(value) => Some(value),
		Field::Bytes(_) => None,
	}
}

/// First occurrence of a field in a protobuf message.
fn field(mut data: &[u8], number: u64) -> Option<Field<'_>> {
	while !data.is_empty() {
		let key = varint(&mut data)?;
		let value = match key & 7 {
			0 => Field::Varint(varint(&mut data)?),
			1 => Field::Bytes(take(&mut data, 8)?),
			2 => {
				let len = varint(&mut data)?;
				Field::Bytes(take(&mut data, usize::try_from(len).ok()?)?)
			}
			5 => Field::Bytes(take(&mut data, 4)?),
			_ => return None,
		};
		if key >> 3 == number {
			return Some(value);
		}
	}
	None
}

fn take<'a>(data: &mut &'a [u8], len: usize) -> Option<&'a [u8]> {
	let (head, rest) = data.split_at_checked(len)?;
	*data = rest;
	Some(head)
}

fn varint(data: &mut &[u8]) -> Option<u64> {
	let mut value = 0;
	for shift in (0..64).step_by(7) {
		let byte = take(data, 1)?[0];
		value |= u64::from(byte & 0x7f) << shift;
		if byte < 0x80 {
			return Some(value);
		}
	}
	None
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn reads_nested_usage() {
		// 1 { 2: 1, 9 { 10 { 1: 300, 4: 512000 } } }
		let usage = [0x08, 0xac, 0x02, 0x20, 0x80, 0xa0, 0x1f];
		let mut data = vec![0x0a, 13, 0x10, 0x01, 0x4a, 9, 0x52, 7];
		data.extend(usage);
		assert_eq!(parse_context(&data), Some(Context { used: 300, window: 512_000 }));
		assert_eq!(parse_context(&data[..9]), None);
		assert_eq!(parse_context(&[]), None);
	}
}
