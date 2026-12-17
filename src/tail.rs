//! Incremental reader for append-only JSONL files.

use std::fs::File;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::Path;

#[derive(Default)]
pub struct Tail {
	offset: u64,
}

impl Tail {
	/// Call `f` with each complete line added since the last call.
	/// Returns false if the file was replaced by a shorter one; the caller should then start over.
	pub fn read(&mut self, path: &Path, mut f: impl FnMut(&str)) -> bool {
		let Ok(mut file) = File::open(path) else { return true };
		let len = file.metadata().map(|m| m.len()).unwrap_or(0);
		if len < self.offset {
			return false;
		}
		if len == self.offset || file.seek(SeekFrom::Start(self.offset)).is_err() {
			return true;
		}
		let mut reader = BufReader::new(file);
		let mut line = Vec::new();
		// A line without its newline is still being written: leave it for the next call.
		while reader.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) && line.ends_with(b"\n") {
			self.offset += line.len() as u64;
			f(&String::from_utf8_lossy(&line));
			line.clear();
		}
		true
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::io::Write;

	#[test]
	fn reads_only_complete_new_lines() {
		let path = std::env::temp_dir().join(format!("tmuxdeck-tail-{}", std::process::id()));
		let mut file = File::create(&path).unwrap();
		let mut tail = Tail::default();
		let mut seen = Vec::new();
		write!(file, "one\ntw").unwrap();
		assert!(tail.read(&path, |l| seen.push(l.trim().to_string())));
		writeln!(file, "o").unwrap();
		assert!(tail.read(&path, |l| seen.push(l.trim().to_string())));
		assert_eq!(seen, ["one", "two"]);
		File::create(&path).unwrap();
		assert!(!tail.read(&path, |_| ()));
		std::fs::remove_file(path).unwrap();
	}
}
