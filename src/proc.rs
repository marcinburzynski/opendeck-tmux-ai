//! Process tree lookups through /proc.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

struct Process {
	comm: String,
	ppid: i32,
	/// Start time in clock ticks since boot.
	start: u64,
}

#[derive(Default)]
pub struct Processes {
	all: HashMap<i32, Process>,
	children: HashMap<i32, Vec<i32>>,
	boot_ms: i64,
	/// When everything was last read.
	scanned: Option<Instant>,
}

/// How often everything is read again, to notice old processes that now run another command.
const RESCAN: Duration = Duration::from_secs(5);
/// Age in clock ticks below which a process may still be about to run its actual command.
const YOUNG: u64 = 500;
/// Parent of all kernel threads, which never change.
const KTHREADD: i32 = 2;

impl Processes {
	/// Update the process list. Most processes do not change, so only read those that may have.
	pub fn refresh(&mut self) {
		let rescan = self.scanned.is_none_or(|at| at.elapsed() >= RESCAN);
		if rescan {
			self.scanned = Some(Instant::now());
		}
		// `btime` in /proc/stat only has whole seconds.
		let uptime = fs::read_to_string("/proc/uptime").ok().and_then(|s| s.split(' ').next()?.parse::<f64>().ok());
		let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |time| time.as_millis() as i64);
		self.boot_ms = uptime.map_or(0, |uptime| now - (uptime * 1000.0) as i64);
		let ticks = (uptime.unwrap_or(0.0) * 100.0) as u64;

		let pids: Vec<i32> = fs::read_dir("/proc")
			.into_iter()
			.flatten()
			.flatten()
			.filter_map(|entry| entry.file_name().to_str()?.parse().ok())
			.collect();
		let alive: HashSet<i32> = pids.iter().copied().collect();
		self.all.retain(|pid, _| alive.contains(pid));
		self.children.clear();
		for pid in pids {
			let is_current = self.all.get(&pid).is_some_and(|p| {
				// A process whose parent has ended gets another one.
				p.ppid == KTHREADD || (!rescan && p.start + YOUNG < ticks && (p.ppid == 0 || alive.contains(&p.ppid)))
			});
			if !is_current {
				match fs::read_to_string(format!("/proc/{pid}/stat")).ok().and_then(|s| parse_stat(&s)) {
					Some(process) => self.all.insert(pid, process),
					None => self.all.remove(&pid),
				};
			}
			if let Some(process) = self.all.get(&pid) {
				self.children.entry(process.ppid).or_default().push(pid);
			}
		}
	}

	/// The process closest to `root` in its process tree whose command `matches`, with the result of the match.
	pub fn find<T>(&self, root: i32, matches: impl Fn(&str) -> Option<T>) -> Option<(T, i32)> {
		let mut queue = VecDeque::from([root]);
		while let Some(pid) = queue.pop_front() {
			if let Some(found) = self.all.get(&pid).and_then(|p| matches(&p.comm)) {
				return Some((found, pid));
			}
			queue.extend(self.children.get(&pid).into_iter().flatten());
		}
		None
	}

	/// A direct child of `pid` called `comm`.
	pub fn child(&self, pid: i32, comm: &str) -> Option<i32> {
		self.children.get(&pid)?.iter().copied().find(|child| self.all.get(child).is_some_and(|p| p.comm == comm))
	}

	pub fn children(&self, pid: i32) -> &[i32] {
		self.children.get(&pid).map_or(&[], Vec::as_slice)
	}

	/// Processes below `root` that were started with an environment variable set to `value`, without their descendants.
	pub fn with_env(&self, root: i32, name: &str, value: &str) -> Vec<i32> {
		let mut found = Vec::new();
		let mut queue = self.children(root).to_vec();
		while let Some(pid) = queue.pop() {
			if env(pid, name).is_some_and(|v| v == value) {
				found.push(pid);
			} else {
				queue.extend(self.children(pid));
			}
		}
		found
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

	/// Unix time in ms at which a process started.
	pub fn start_ms(&self, pid: i32) -> Option<i64> {
		Some(self.boot_ms + self.all.get(&pid)?.start as i64 * 10)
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

/// Variable in the environment that a process was started with.
pub fn env(pid: i32, name: &str) -> Option<String> {
	let environment = fs::read(format!("/proc/{pid}/environ")).ok()?;
	let value = environment.split(|&b| b == 0).find_map(|v| v.strip_prefix(name.as_bytes())?.strip_prefix(b"="))?;
	Some(String::from_utf8_lossy(value).into_owned())
}

/// File that the standard output of a process goes to.
pub fn stdout(pid: i32) -> Option<PathBuf> {
	fs::read_link(format!("/proc/{pid}/fd/1")).ok()
}

pub fn cwd(pid: i32) -> Option<PathBuf> {
	fs::read_link(Path::new("/proc").join(pid.to_string()).join("cwd")).ok()
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn follows_processes_that_come_and_go() {
		let me = std::process::id() as i32;
		let mut processes = Processes::default();
		processes.refresh();
		assert!(processes.start_ms(me).is_some());
		let mut child = std::process::Command::new("sleep").arg("60").spawn().unwrap();
		let pid = child.id() as i32;
		processes.refresh();
		assert_eq!(processes.child(me, "sleep"), Some(pid));
		child.kill().unwrap();
		child.wait().unwrap();
		processes.refresh();
		assert!(processes.start_ms(pid).is_none() && !processes.children(me).contains(&pid));
	}

	#[test]
	fn parses_stat_with_odd_comm() {
		let p = parse_stat("42 (a (b) c) S 7 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 12345 0 0").unwrap();
		assert_eq!((p.comm.as_str(), p.ppid, p.start), ("a (b) c", 7, 12345));
	}
}
