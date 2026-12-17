//! OpenCode keeps sessions in one SQLite database. The terminal title says which session a TUI shows.

use std::collections::HashMap;
use std::io::Read;

use base64::Engine;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;

use super::{Context, Reading, Status, home, open_db};
use crate::proc::{self, Processes};
use crate::tmux::{self, Pane};

#[derive(Default)]
pub struct Reader {
	db: Option<Connection>,
	/// Context windows by (provider, model).
	windows: HashMap<(String, String), u64>,
}

struct Session {
	id: String,
	title: String,
	busy: bool,
}

/// `?1` is the start time of OpenCode: anything busy since before that was cut off by a crash.
const BUSY: &str = "coalesce(time_busy, 0) >= ?1 and coalesce(time_busy, 0) > coalesce(time_idle, 0)";

impl Reader {
	pub fn read(&mut self, pid: i32, pane: &Pane, processes: &Processes) -> Reading {
		// On the home screen the title is just "OpenCode".
		let Some(title) = pane.title.strip_prefix("OC | ") else {
			return Reading { status: Status::Idle, ..Default::default() };
		};
		if self.db.is_none() {
			self.db = open_db(&home(".local/share/opencode/opencode.db"));
		}
		let Some(db) = &self.db else {
			return Reading::default();
		};
		let directory = proc::cwd(pid).unwrap_or_default();
		let since = processes.oldest_start_ms("opencode").unwrap_or(0);
		let session = match find_session(db, title, &directory.to_string_lossy(), since) {
			Ok(Some(session)) => session,
			Ok(None) => return Reading::default(),
			Err(error) => {
				log::warn!("OpenCode database: {error}");
				self.db = None;
				return Reading::default();
			}
		};
		let subagents = busy_children(db, &session.id, since).unwrap_or(0);
		let status = if !session.busy && subagents == 0 {
			Status::Idle
		} else if has_open_question(db, &session.id).unwrap_or(false)
			// Permission prompts only exist in the server's memory and on screen.
			|| tmux::capture(&pane.id).contains("Permission required")
		{
			Status::Question
		} else {
			Status::Running { subagents }
		};
		let usage = last_usage(db, &session.id).ok().flatten();
		let context = usage.and_then(|(provider, model, used)| {
			let key = (provider, model);
			if !self.windows.contains_key(&key) {
				self.windows = load_windows(db).unwrap_or_default();
				// Remember misses too, so that an unknown model does not reload the catalog on every poll.
				self.windows.entry(key.clone()).or_insert(0);
			}
			let window = self.windows[&key];
			(window > 0).then_some(Context { used, window })
		});
		Reading {
			status,
			context,
			shells: background_shells(db, &session.id, since).unwrap_or(0),
			title: Some(session.title),
		}
	}
}

fn find_session(db: &Connection, title: &str, directory: &str, since: i64) -> rusqlite::Result<Option<Session>> {
	// Long titles are cut off in the terminal title.
	let prefix = title.trim_end_matches('…').trim_end_matches("...");
	db.prepare_cached(&format!(
		"select id, title, {BUSY} from session_v2
		 where parent_id is null and time_archived is null and substr(title, 1, length(?2)) = ?2
		 order by directory = ?3 desc, title = ?2 desc, time_updated desc limit 1"
	))?
	.query_row(params![since, prefix, directory], |row| {
		Ok(Session {
			id: row.get(0)?,
			title: row.get(1)?,
			busy: row.get(2)?,
		})
	})
	.optional()
}

fn busy_children(db: &Connection, session: &str, since: i64) -> rusqlite::Result<usize> {
	db.prepare_cached(&format!("select count(*) from session_v2 where parent_id = ?2 and {BUSY}"))?
		.query_row(params![since, session], |row| row.get::<_, i64>(0))
		.map(|n| n as usize)
}

fn background_shells(db: &Connection, session: &str, since: i64) -> rusqlite::Result<usize> {
	db.prepare_cached(
		"select count(*) from job where session_id = ?2 and kind = 'shell' and status = 'running' and time_created >= ?1",
	)?
	.query_row(params![since, session], |row| row.get::<_, i64>(0))
	.map(|n| n as usize)
}

fn has_open_question(db: &Connection, session: &str) -> rusqlite::Result<bool> {
	db.prepare_cached(
		"select exists (
			select 1 from session_part p join session_v2 s on s.id = p.session_id
			where (s.id = ?1 or s.parent_id = ?1) and p.time_created >= s.time_busy and p.type = 'tool'
			and json_extract(p.data, '$.name') = 'question' and json_extract(p.data, '$.state.status') = 'running')",
	)?
	.query_row([session], |row| row.get(0))
}

/// Provider, model and context size of the last finished response.
fn last_usage(db: &Connection, session: &str) -> rusqlite::Result<Option<(String, String, u64)>> {
	let json: Option<String> = db
		.prepare_cached(
			"select data from session_message
			 where session_id = ?1 and type = 'assistant' and json_extract(data, '$.tokens') is not null
			 order by seq desc limit 1",
		)?
		.query_row([session], |row| row.get(0))
		.optional()?;
	Ok(json.and_then(|json| parse_usage(&json)))
}

fn parse_usage(json: &str) -> Option<(String, String, u64)> {
	let message: Value = serde_json::from_str(json).ok()?;
	let used = ["/input", "/output", "/reasoning", "/cache/read", "/cache/write"]
		.iter()
		.filter_map(|path| message["tokens"].pointer(path)?.as_u64())
		.sum();
	let model = &message["model"];
	Some((model["providerID"].as_str()?.into(), model["id"].as_str()?.into(), used))
}

/// Read OpenCode's cached model catalog: JSON holding base64-encoded, gzipped JSON.
fn load_windows(db: &Connection) -> Option<HashMap<(String, String), u64>> {
	let json: String = db
		.query_row(
			"select value from kv where key like 'models-dev:%:catalog' order by time_updated desc limit 1",
			[],
			|row| row.get(0),
		)
		.ok()?;
	let wrapper: Value = serde_json::from_str(&json).ok()?;
	let packed = base64::engine::general_purpose::STANDARD.decode(wrapper["base"].as_str()?).ok()?;
	let mut catalog = String::new();
	flate2::read::GzDecoder::new(&packed[..]).read_to_string(&mut catalog).ok()?;
	let providers: Value = serde_json::from_str(&catalog).ok()?;
	let mut windows = HashMap::new();
	for provider in providers.as_array()? {
		for model in provider["models"].as_array().into_iter().flatten() {
			if let (Some(provider), Some(id), Some(window)) =
				(provider["info"]["id"].as_str(), model["id"].as_str(), model["limit"]["context"].as_u64())
			{
				windows.insert((provider.into(), id.into()), window);
			}
		}
	}
	Some(windows)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn adds_up_tokens() {
		let json = r#"{"model":{"id":"m","providerID":"p"},
			"tokens":{"input":30,"output":6,"reasoning":50,"cache":{"read":24064,"write":0}}}"#;
		assert_eq!(parse_usage(json), Some(("p".into(), "m".into(), 24150)));
	}

	#[test]
	fn counts_background_shells() {
		let db = Connection::open_in_memory().unwrap();
		db.execute_batch(
			"create table job (session_id, kind, status, time_created);
			 insert into job values ('a', 'shell', 'running', 110), ('a', 'shell', 'running', 120);
			 insert into job values ('a', 'shell', 'completed', 110), ('a', 'subagent', 'running', 110);
			 insert into job values ('a', 'shell', 'running', 50), ('b', 'shell', 'running', 110);",
		)
		.unwrap();
		assert_eq!(background_shells(&db, "a", 100).unwrap(), 2);
	}

	#[test]
	fn finds_session_and_ignores_stale_busy() {
		let db = Connection::open_in_memory().unwrap();
		db.execute_batch(
			"create table session_v2 (id, parent_id, title, directory, time_busy, time_idle, time_updated, time_archived);
			 insert into session_v2 values ('old', null, 'Fix bug', '/a', 50, null, 1, null);
			 insert into session_v2 values ('new', null, 'Fix bug in parser', '/b', 200, 150, 2, null);
			 insert into session_v2 values ('kid', 'new', 'x', '/b', 210, null, 2, null);
			 insert into session_v2 values ('done', 'new', 'x', '/b', 210, 220, 2, null);",
		)
		.unwrap();
		let s = find_session(&db, "Fix bug", "/a", 100).unwrap().unwrap();
		assert_eq!((s.id.as_str(), s.busy), ("old", false));
		let s = find_session(&db, "Fix bug in pa…", "/b", 100).unwrap().unwrap();
		assert_eq!((s.id.as_str(), s.busy), ("new", true));
		assert_eq!(busy_children(&db, "new", 100).unwrap(), 1);
	}
}
