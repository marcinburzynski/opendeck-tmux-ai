//! Finds out what each AI agent is doing by reading the state it already keeps on disk.
//! Nothing here writes to, or needs configuration in, the agents themselves.

mod agy;
mod claude;
mod codex;
mod opencode;

use std::path::PathBuf;

use crate::proc::Processes;
use crate::tmux::Pane;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
	Claude,
	Codex,
	OpenCode,
	Agy,
}

impl Kind {
	pub const ALL: [Kind; 4] = [Kind::Claude, Kind::Codex, Kind::OpenCode, Kind::Agy];

	pub fn command(self) -> &'static str {
		match self {
			Kind::Claude => "claude",
			Kind::Codex => "codex",
			Kind::OpenCode => "opencode",
			Kind::Agy => "agy",
		}
	}

	pub fn from_command(command: &str) -> Option<Self> {
		Self::ALL.into_iter().find(|kind| kind.command() == command)
	}
}

/// Ordered by how much the state deserves attention.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Status {
	/// The agent is there but its state could not be read.
	#[default]
	Unknown,
	Idle,
	Running {
		subagents: usize,
	},
	/// Waiting for an answer or a permission.
	Question,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Context {
	pub used: u64,
	pub window: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Agent {
	pub kind: Kind,
	pub status: Status,
	pub context: Option<Context>,
	/// Shell commands that run in the background.
	pub shells: usize,
}

/// What a reader found out about one agent process.
#[derive(Debug, Default)]
pub struct Reading {
	status: Status,
	context: Option<Context>,
	shells: usize,
	/// Name of the chat. None until the agent has come up with one.
	title: Option<String>,
}

/// Readers for every agent, with the caches they keep between polls.
#[derive(Default)]
pub struct Readers {
	claude: claude::Reader,
	codex: codex::Reader,
	opencode: opencode::Reader,
}

impl Readers {
	/// The agent running in `panes` and the title of its chat. With several, the one that needs attention most.
	pub fn read(&mut self, panes: &[Pane], processes: &Processes) -> Option<(Agent, Option<String>)> {
		panes
			.iter()
			.filter_map(|pane| {
				// The closest one: agents started by another agent are ignored.
				let (kind, pid) = processes.find(pane.pid, Kind::from_command)?;
				let reading = match kind {
					Kind::Claude => self.claude.read(pid, pane, processes),
					Kind::Codex => self.codex.read(pid, pane, processes),
					Kind::OpenCode => self.opencode.read(pid, pane, processes),
					Kind::Agy => agy::read(pid, processes),
				};
				let agent = Agent {
					kind,
					status: reading.status,
					context: reading.context,
					shells: reading.shells,
				};
				Some((agent, reading.title.filter(|title| !title.trim().is_empty())))
			})
			.max_by_key(|(agent, _)| agent.status)
	}

	/// Drop cached state of sessions that were not read since the previous call.
	pub fn end_poll(&mut self) {
		self.claude.end_poll();
		self.codex.end_poll();
	}
}

pub fn home(path: &str) -> PathBuf {
	PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(path)
}

pub fn open_db(path: &std::path::Path) -> Option<rusqlite::Connection> {
	let db = rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
	db.busy_timeout(std::time::Duration::from_millis(100)).ok()?;
	Some(db)
}
