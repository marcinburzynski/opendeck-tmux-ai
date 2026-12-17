//! Finds Neovim in tmux panes and reads the state of the Git repository it works in.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use notify::{EventKindMask, PathOp, RecommendedWatcher, Watcher};

use crate::proc::{self, Processes};
use crate::tmux::Pane;

pub const COMMAND: &str = "nvim";

/// Git looks at every file when it is asked what changed, so never ask more often than this.
const FRESH: Duration = Duration::from_secs(2);
/// When to ask without a sign of changes, in case one was missed or files can not be watched.
const FALLBACK: Duration = Duration::from_secs(30);

/// Lines that differ between HEAD and the working tree, staged or not. Untracked files do not count.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Changes {
	pub added: u64,
	pub removed: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Nvim {
	/// None outside a repository and before its first commit.
	pub changes: Option<Changes>,
}

#[derive(Clone, Default, PartialEq)]
struct Repository {
	/// Short commit hash when no branch is checked out, None outside a repository.
	branch: Option<String>,
	changes: Option<Changes>,
}

struct Entry {
	repository: Repository,
	read_at: Instant,
	/// Top of the working tree and the directory that Git keeps its own files in. None outside a repository.
	directories: Option<(PathBuf, PathBuf)>,
	stamp: Stamp,
	/// None if files can not be watched.
	watch: Option<Watch>,
	/// Whether it was needed since the last poll.
	seen: bool,
}

/// Notices when a file that is tracked by Git changes.
struct Watch {
	changed: Arc<AtomicBool>,
	_watcher: RecommendedWatcher,
}

/// Modification times of files that Git writes on commits, checkouts and when something is staged.
type Stamp = [Option<SystemTime>; 3];

#[derive(Default)]
pub struct Reader {
	repositories: HashMap<PathBuf, Entry>,
}

impl Reader {
	/// The Neovim running in `panes` and its Git branch. With several, the one in the active pane.
	pub fn read(&mut self, panes: &[Pane], processes: &Processes) -> Option<(Nvim, Option<String>)> {
		let find = |pane: &Pane| processes.find(pane.pid, |comm| (comm == COMMAND).then_some(()));
		let active = panes.iter().filter(|p| p.active);
		let (_, pid) = active.chain(panes.iter().filter(|p| !p.active)).find_map(find)?;
		// The terminal UI runs the editor itself in a child process, which is the one that follows `:cd`.
		let editor = processes.child(pid, COMMAND).unwrap_or(pid);
		let repository = proc::cwd(editor).map(|directory| self.repository(directory)).unwrap_or_default();
		Some((Nvim { changes: repository.changes }, repository.branch))
	}

	fn repository(&mut self, directory: PathBuf) -> Repository {
		let mut old = self.repositories.remove(&directory);
		let mut watch = None;
		if let Some(entry) = &mut old {
			entry.seen = true;
			let age = entry.read_at.elapsed();
			let same_stamp = entry.stamp == stamp(entry.directories.as_ref());
			let has_changes = entry.watch.as_ref().is_some_and(|w| w.changed.load(Ordering::Relaxed));
			let is_old = age >= FALLBACK;
			if age < FRESH || (same_stamp && !has_changes && !is_old) {
				let repository = entry.repository.clone();
				self.repositories.extend(old.map(|entry| (directory, entry)));
				return repository;
			}
			// Git may have added or replaced directories, which are not watched then.
			if same_stamp && !is_old {
				watch = entry.watch.take();
			}
		}
		let directories = old.and_then(|entry| entry.directories).or_else(|| find_directories(&directory));
		// All of this comes before reading, so that a change in the meantime is not missed.
		let stamp = stamp(directories.as_ref());
		if let Some(watch) = &watch {
			watch.changed.store(false, Ordering::Relaxed);
		}
		let watch = watch.or_else(|| Watch::new(&directories.as_ref()?.0));
		let repository = read_repository(&directory);
		let entry =
			Entry { repository: repository.clone(), read_at: Instant::now(), directories, stamp, watch, seen: true };
		self.repositories.insert(directory, entry);
		repository
	}

	pub fn end_poll(&mut self) {
		self.repositories.retain(|_, entry| std::mem::take(&mut entry.seen));
	}
}

impl Watch {
	fn new(top: &Path) -> Option<Self> {
		let tracked: HashSet<PathBuf> =
			git(top, &["ls-files", "-z"])?.split_terminator('\0').map(|file| top.join(file)).collect();
		// Only directories with tracked files: there can be many times as many others, like those in `node_modules`.
		let directories: HashSet<PathBuf> = tracked.iter().filter_map(|file| file.parent()).map(Into::into).collect();
		let paths = directories.into_iter().filter(|dir| dir.is_dir()).map(PathOp::watch_non_recursive).collect();
		let changed = Arc::new(AtomicBool::new(false));
		let flag = changed.clone();
		let on_event = move |event: notify::Result<notify::Event>| {
			if event.map_or(true, |event| event.need_rescan() || event.paths.iter().any(|path| tracked.contains(path))) {
				flag.store(true, Ordering::Relaxed);
			}
		};
		let kinds = EventKindMask::CREATE | EventKindMask::REMOVE | EventKindMask::MODIFY_NAME | EventKindMask::MODIFY_DATA;
		let mut watcher =
			RecommendedWatcher::new(on_event, notify::Config::default().with_event_kinds(kinds)).ok()?;
		if let Err(error) = watcher.update_paths(paths) {
			log::info!("Not watching {}: {error}", top.display());
			return None;
		}
		Some(Self { changed, _watcher: watcher })
	}
}

fn find_directories(directory: &Path) -> Option<(PathBuf, PathBuf)> {
	let output = git(directory, &["rev-parse", "--show-toplevel", "--absolute-git-dir"])?;
	let (top, git_directory) = output.trim_end_matches('\n').split_once('\n')?;
	Some((top.into(), git_directory.into()))
}

fn stamp(directories: Option<&(PathBuf, PathBuf)>) -> Stamp {
	["HEAD", "logs/HEAD", "index"]
		.map(|file| std::fs::metadata(directories?.1.join(file)).ok()?.modified().ok())
}

fn read_repository(directory: &Path) -> Repository {
	let branch = git(directory, &["symbolic-ref", "--short", "-q", "HEAD"])
		.or_else(|| git(directory, &["rev-parse", "--short", "HEAD"]))
		.map(|name| name.trim().to_string());
	let changes = branch
		.is_some()
		.then(|| git(directory, &["diff", "--numstat", "--no-ext-diff", "HEAD"]))
		.flatten()
		.map(|output| parse_numstat(&output));
	Repository { branch, changes }
}

fn git(directory: &Path, args: &[&str]) -> Option<String> {
	let out = Command::new("git")
		// Never take the index lock: that could make a command the user runs at the same time fail.
		.arg("--no-optional-locks")
		.arg("-C")
		.arg(directory)
		.args(args)
		.output()
		.ok()?;
	out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Add up `added<TAB>removed<TAB>path` lines. Binary files have dashes for numbers.
fn parse_numstat(output: &str) -> Changes {
	let mut changes = Changes::default();
	for line in output.lines() {
		let mut numbers = line.split('\t').map(|n| n.parse::<u64>().unwrap_or(0));
		changes.added += numbers.next().unwrap_or(0);
		changes.removed += numbers.next().unwrap_or(0);
	}
	changes
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn adds_up_changed_lines() {
		let changes = parse_numstat("30\t2\tsrc/a.rs\n-\t-\tlogo.png\n5\t0\t12\n");
		assert_eq!(changes, Changes { added: 35, removed: 2 });
		assert_eq!(parse_numstat(""), Changes::default());
	}

	#[test]
	fn reads_branch_and_changes() {
		let dir = std::env::temp_dir().join(format!("tmuxdeck-git-{}", std::process::id()));
		std::fs::create_dir_all(&dir).unwrap();
		let run = |args: &[&str]| git(&dir, args).unwrap_or_else(|| panic!("git {args:?} failed"));
		let file = dir.join("file");

		run(&["init", "-q", "-b", "topic/one"]);
		let unborn = read_repository(&dir);
		assert_eq!((unborn.branch.as_deref(), unborn.changes), (Some("topic/one"), None));

		std::fs::write(&file, "a\nb\n").unwrap();
		run(&["add", "file"]);
		run(&[
			"-c", "user.name=t", "-c", "user.email=t@localhost", "-c", "commit.gpgsign=false",
			"-c", "core.hooksPath=/dev/null", "commit", "-q", "-m", "t",
		]);
		assert_eq!(read_repository(&dir).changes, Some(Changes::default()));

		// Staged and unstaged changes both count.
		std::fs::write(&file, "a\nb\nc\n").unwrap();
		run(&["add", "file"]);
		std::fs::write(&file, "b\nc\nd\n").unwrap();
		assert_eq!(read_repository(&dir).changes, Some(Changes { added: 2, removed: 1 }));

		let mut reader = Reader::default();
		let mut read_later = |seconds| {
			// Give events time to arrive.
			std::thread::sleep(Duration::from_millis(50));
			if let Some(entry) = reader.repositories.get_mut(&dir) {
				assert!(entry.watch.is_some());
				entry.read_at -= Duration::from_secs(seconds);
			}
			reader.repository(dir.clone()).changes.unwrap().added
		};
		assert_eq!(read_later(0), 2);
		// Saved in place, and by replacing the file. Not too soon after the last time.
		std::fs::write(&file, "b\nc\nd\ne\n").unwrap();
		assert_eq!([read_later(1), read_later(1)], [2, 3]);
		std::fs::write(dir.join("new"), "b\nc\nd\ne\nf\n").unwrap();
		std::fs::rename(dir.join("new"), &file).unwrap();
		assert_eq!(read_later(2), 4);
		std::fs::write(&file, "b\n").unwrap();
		run(&["add", "file"]);
		assert_eq!(read_later(2), 0);
		// Directories that were added later are watched too.
		std::fs::create_dir(dir.join("sub")).unwrap();
		std::fs::write(dir.join("sub/file"), "a\n").unwrap();
		run(&["add", "sub/file"]);
		assert_eq!(read_later(2), 1);
		std::fs::write(dir.join("sub/file"), "a\nb\n").unwrap();
		assert_eq!(read_later(2), 2);
		// Git is not asked because of files that it does not track.
		std::fs::write(dir.join("sub/log"), "a\n").unwrap();
		std::thread::sleep(Duration::from_millis(50));
		let is_changed = |entry: &Entry| entry.watch.as_ref().unwrap().changed.load(Ordering::Relaxed);
		assert!(!is_changed(&reader.repositories[&dir]));

		run(&["checkout", "-q", "--detach"]);
		let hash = run(&["rev-parse", "--short", "HEAD"]);
		assert_eq!(read_repository(&dir).branch.as_deref(), Some(hash.trim()));
		std::fs::remove_dir_all(dir).unwrap();
	}
}
