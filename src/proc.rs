//! Process tree lookups through /proc.

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};

use crate::agents::Kind;

struct Process {
	comm: String,
	ppid: i32,
	/// Start time in clock ticks since boot.
	start: u64,
}

pub struct Processes {
	all: HashMap<i32, Process>,
	children: HashMap<i32, Vec<i32>>,
	boot_ms: i64,
}

impl Processes {
	pub fn scan() -> Self {
		let mut all = HashMap::new();
		let mut children: HashMap<i32, Vec<i32>> = HashMap::new();
		for entry in fs::read_dir("/proc").into_iter().flatten().flatten() {
			let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse().ok()) else {
				continue;
			};
			let Some(process) = fs::read_to_string(entry.path().join("stat")).ok().and_then(|s| parse_stat(&s)) else {
				continue;
			};
			children.entry(process.ppid).or_default().push(pid);
			all.insert(pid, process);
		}
		let boot_ms = fs::read_to_string("/proc/stat")
			.ok()
			.and_then(|s| s.lines().find_map(|l| l.strip_prefix("btime ")?.trim().parse::<i64>().ok()))
			.unwrap_or(0)
			* 1000;
		Self { all, children, boot_ms }
	}

	/// The agent closest to `root` in its process tree. Agents started by another agent are ignored.
	pub fn find_agent(&self, root: i32) -> Option<(Kind, i32)> {
		let mut queue = VecDeque::from([root]);
		while let Some(pid) = queue.pop_front() {
			if let Some(kind) = self.all.get(&pid).and_then(|p| Kind::from_command(&p.comm)) {
				return Some((kind, pid));
			}
			queue.extend(self.children.get(&pid).into_iter().flatten());
		}
		None
	}

	/// PIDs of all processes called `comm`.
	pub fn named(&self, comm: &str) -> impl Iterator<Item = i32> {
		self.all.iter().filter(move |(_, p)| p.comm == comm).map(|(&pid, _)| pid)
	}

	/// Unix time in ms at which the oldest process called `comm` started.
	pub fn oldest_start_ms(&self, comm: &str) -> Option<i64> {
		// USER_HZ is 100 on every Linux architecture we build for.
		let ticks = self.all.values().filter(|p| p.comm == comm).map(|p| p.start).min()?;
		Some(self.boot_ms + ticks as i64 * 10)
	}
}

fn parse_stat(stat: &str) -> Option<Process> {
	// comm is in parentheses and may itself contain spaces and parentheses.
	let (open, close) = (stat.find('(')?, stat.rfind(')')?);
	let rest: Vec<&str> = stat[close + 1..].split_whitespace().collect();
	Some(Process {
		comm: stat[open + 1..close].into(),
		ppid: rest.get(1)?.parse().ok()?,
		start: rest.get(19)?.parse().ok()?,
	})
}

/// Paths of the files a process has open, without duplicates.
pub fn open_files(pid: i32) -> Vec<PathBuf> {
	let mut files: Vec<PathBuf> = fs::read_dir(format!("/proc/{pid}/fd"))
		.into_iter()
		.flatten()
		.flatten()
		.filter_map(|fd| fs::read_link(fd.path()).ok())
		.filter(|p| p.is_absolute() && !p.starts_with("/dev") && !p.starts_with("/proc"))
		.collect();
	files.sort();
	files.dedup();
	files
}

/// Command line of a process, including the command itself.
pub fn args(pid: i32) -> Vec<String> {
	let line = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
	line.split(|&b| b == 0).map(|arg| String::from_utf8_lossy(arg).into_owned()).collect()
}

pub fn cwd(pid: i32) -> Option<PathBuf> {
	fs::read_link(Path::new("/proc").join(pid.to_string()).join("cwd")).ok()
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn parses_stat_with_odd_comm() {
		let p = parse_stat("42 (a (b) c) S 7 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 12345 0 0").unwrap();
		assert_eq!((p.comm.as_str(), p.ppid, p.start), ("a (b) c", 7, 12345));
	}
}
