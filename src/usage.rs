//! How much of their usage limits the agents have used up.
//!
//! Nothing here runs on a timer. Limits are learned when something happens:
//! - Claude Code and Antigravity give them to their status line command, which is this program (see `status_line`).
//! - Codex writes them to its rollouts after every response.
//! - OpenCode has to be asked, which happens when a session has finished its turn.
//! - Pressing a key asks an agent through its command line tool.
//!
//! What is known is kept in a file per agent, which is also how the status line command passes it on.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use notify::{EventKind, RecursiveMode, Watcher};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::task::JoinHandle;

use crate::agents::{self, Kind};
use crate::tail::Tail;

/// How long a command may take.
const TIMEOUT: Duration = Duration::from_secs(30);
/// How long to collect file changes before looking at them: they come in bursts.
const BURST: Duration = Duration::from_millis(200);

const HOUR: u32 = 60;
const DAY: u32 = 24 * HOUR;

/// One limit of an agent. Agents only tell how full it is, not how many tokens fit in.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Limit {
	/// Length of the period the limit is for.
	minutes: u32,
	/// What to show instead of the period, to tell apart limits for the same one.
	name: Option<String>,
	percent: u8,
	/// Unix time in seconds. None if the period has not started.
	resets_at: Option<i64>,
}

/// What a key shows about an agent.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Usage {
	pub kind: Kind,
	pub state: State,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum State {
	/// Nothing has told us yet.
	Unknown,
	/// The agent is being asked for the first time.
	Asking,
	/// The agent did not tell, for example because it is logged out.
	Failed,
	Known {
		/// Shortest period first. Empty if the agent has no limits.
		meters: Vec<Meter>,
		/// Time until the fullest limit resets.
		reset: Option<String>,
		/// Whether the agent is being asked right now.
		asking: bool,
		/// Whether asking failed, so that this may be outdated.
		stale: bool,
	},
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Meter {
	/// Usually the length of the period, like "5h" or "7d".
	pub label: String,
	pub percent: u8,
}

/// What we know, shared with the thread that watches files.
#[derive(Default)]
struct Knowledge {
	limits: HashMap<Kind, Vec<Limit>>,
	/// Agents that did not answer when they were last asked.
	failed: HashSet<Kind>,
	/// Unix time in ms at which an OpenCode session last finished a turn.
	opencode_idle: i64,
}

impl Knowledge {
	fn load(&mut self, kind: Kind) {
		if let Some(limits) = load(kind) {
			self.limits.insert(kind, limits);
			self.failed.remove(&kind);
		}
	}
}

/// Keeps track of the usage of every installed agent.
pub struct Monitor {
	kinds: Vec<Kind>,
	knowledge: Arc<Mutex<Knowledge>>,
	/// Agents to ask, one at a time: their tools are heavy.
	queue: VecDeque<Kind>,
	asking: Option<(Kind, JoinHandle<Option<Vec<Limit>>>)>,
	/// Unix time in ms up to which OpenCode's turns are included in its limits.
	opencode_asked: i64,
}

impl Monitor {
	pub fn new() -> Self {
		let knowledge = Arc::<Mutex<Knowledge>>::default();
		let shared = knowledge.clone();
		std::thread::spawn(move || {
			if let Err(error) = watch(&shared) {
				log::error!("Watching for usage limits failed: {error}");
			}
		});
		Self {
			kinds: Kind::ALL.into_iter().filter(|kind| is_installed(kind.command())).collect(),
			knowledge,
			queue: VecDeque::new(),
			asking: None,
			opencode_asked: modified_ms(&file(Kind::OpenCode)),
		}
	}

	/// Ask an agent as soon as possible.
	pub fn ask(&mut self, kind: Kind) {
		let is_asking = self.asking.as_ref().is_some_and(|(asking, _)| *asking == kind);
		if !is_asking && !self.queue.contains(&kind) {
			self.queue.push_back(kind);
		}
	}

	/// Collect an answer and ask the next agent in the queue. Does not wait for it.
	pub async fn update(&mut self) {
		let opencode_idle = self.knowledge.lock().unwrap().opencode_idle;
		if opencode_idle > self.opencode_asked && self.kinds.contains(&Kind::OpenCode) {
			// Only once per turn, even if this fails.
			self.opencode_asked = opencode_idle;
			// What is being asked right now may not include this turn yet.
			if !self.queue.contains(&Kind::OpenCode) {
				self.queue.push_back(Kind::OpenCode);
			}
		}
		if let Some((kind, handle)) = self.asking.take_if(|(_, handle)| handle.is_finished()) {
			let limits = handle.await.ok().flatten();
			let mut knowledge = self.knowledge.lock().unwrap();
			if let Some(limits) = limits {
				store(kind, &limits);
				knowledge.limits.insert(kind, limits);
				knowledge.failed.remove(&kind);
			} else {
				log::warn!("Could not read the usage of {kind:?}");
				knowledge.failed.insert(kind);
			}
		}
		if self.asking.is_none()
			&& let Some(kind) = self.queue.pop_front()
		{
			self.asking = Some((kind, tokio::task::spawn_blocking(move || read(kind))));
		}
	}

	pub fn usages(&self) -> Vec<Usage> {
		let knowledge = self.knowledge.lock().unwrap();
		let state = |kind| {
			let asking = self.queue.contains(&kind) || self.asking.as_ref().is_some_and(|(asking, _)| *asking == kind);
			let failed = knowledge.failed.contains(&kind);
			match knowledge.limits.get(&kind) {
				Some(limits) => known(limits, unix_time(), asking, failed),
				None if asking => State::Asking,
				None if failed => State::Failed,
				None => State::Unknown,
			}
		};
		self.kinds.iter().map(|&kind| Usage { kind, state: state(kind) }).collect()
	}
}

/// Learn limits from files: first what they say now, then whenever they change. Returns only if that fails.
fn watch(knowledge: &Mutex<Knowledge>) -> notify::Result<()> {
	let (sender, events) = mpsc::channel();
	let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
		// Reading a file is an event too. Those would never end, as we read in response.
		if let Ok(event) = event
			&& !matches!(event.kind, EventKind::Access(_))
		{
			let _ = sender.send(event.paths);
		}
	})?;
	let (state, rollouts, opencode) =
		(state_dir(), agents::home(".codex/sessions"), agents::home(".local/share/opencode"));
	fs::create_dir_all(&state)?;
	watcher.watch(&state, RecursiveMode::NonRecursive)?;
	// Agents that are not installed do not have these.
	for (dir, mode) in [(&rollouts, RecursiveMode::Recursive), (&opencode, RecursiveMode::NonRecursive)] {
		if let Err(error) = watcher.watch(dir, mode) {
			log::info!("Not watching {}: {error}", dir.display());
		}
	}

	let mut tails = HashMap::new();
	let mut database = None;
	for kind in Kind::ALL {
		knowledge.lock().unwrap().load(kind);
	}
	if let Some((at, limits)) = newest_codex_limits(&rollouts)
		&& at * 1_000 > modified_ms(&file(Kind::Codex))
	{
		store(Kind::Codex, &limits);
	}
	knowledge.lock().unwrap().opencode_idle = last_idle(&mut database, &opencode);

	while let Ok(mut paths) = events.recv() {
		std::thread::sleep(BURST);
		paths.extend(events.try_iter().flatten());
		let paths: HashSet<PathBuf> = paths.into_iter().collect();
		for kind in Kind::ALL.into_iter().filter(|&kind| paths.contains(&file(kind))) {
			knowledge.lock().unwrap().load(kind);
		}
		for rollout in paths.iter().filter(|path| path.starts_with(&rollouts) && is_jsonl(path)) {
			if let Some((_, limits)) = codex_limits(rollout, tails.entry(rollout.clone()).or_default()) {
				store(Kind::Codex, &limits);
			}
		}
		if paths.iter().any(|path| path.starts_with(&opencode) && is_database(path)) {
			let idle = last_idle(&mut database, &opencode);
			let mut knowledge = knowledge.lock().unwrap();
			knowledge.opencode_idle = knowledge.opencode_idle.max(idle);
		}
	}
	Ok(())
}

fn is_jsonl(path: &Path) -> bool {
	path.extension().is_some_and(|extension| extension == "jsonl")
}

fn is_database(path: &Path) -> bool {
	path.file_name().is_some_and(|name| name == "opencode.db" || name == "opencode.db-wal")
}

/// The last limits that were added to a rollout, with their Unix time.
fn codex_limits(rollout: &Path, tail: &mut Tail) -> Option<(i64, Vec<Limit>)> {
	let mut last = None;
	let is_complete = tail.read(rollout, |line| {
		if line.contains("\"rate_limits\":{") {
			last = Some(line.to_string());
		}
	});
	if !is_complete {
		*tail = Tail::default();
	}
	parse_codex_event(&serde_json::from_str(&last?).ok()?)
}

fn newest_codex_limits(dir: &Path) -> Option<(i64, Vec<Limit>)> {
	let mut rollouts = Vec::new();
	let mut dirs = vec![dir.to_path_buf()];
	while let Some(dir) = dirs.pop() {
		for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
			let path = entry.path();
			if entry.file_type().is_ok_and(|t| t.is_dir()) {
				dirs.push(path);
			} else if is_jsonl(&path) {
				rollouts.push((modified_ms(&path), path));
			}
		}
	}
	rollouts.sort();
	// The newest ones may not have had a response yet.
	rollouts.iter().rev().take(5).filter_map(|(_, path)| codex_limits(path, &mut Tail::default())).max_by_key(|(at, _)| *at)
}

/// Unix time in ms at which a session last finished a turn. Subagents do not count: their session goes on.
fn last_idle(database: &mut Option<Connection>, dir: &Path) -> i64 {
	if database.is_none() {
		*database = agents::open_db(&dir.join("opencode.db"));
	}
	let Some(db) = database else { return 0 };
	db.query_row("select coalesce(max(time_idle), 0) from session_v2 where parent_id is null", [], |row| row.get(0))
		.unwrap_or_else(|error| {
			log::warn!("OpenCode database: {error}");
			0
		})
}

/// Stands in for an agent's status line command: keeps the limits that the agent passes to it, then runs `command`, which is
/// the command that was there before. Returns its exit code.
pub fn status_line(agent: &str, command: &[String]) -> i32 {
	let mut input = Vec::new();
	let _ = std::io::stdin().read_to_end(&mut input);
	// Only the limits are kept: the rest can be private.
	if let Some(kind) = Kind::from_command(agent)
		&& let Ok(status) = serde_json::from_slice(&input)
		&& let Some(new) = parse_status(kind, &status)
	{
		let old = load(kind);
		let limits = merge(old.as_deref().unwrap_or_default(), new, unix_time());
		if old.as_ref() != Some(&limits) {
			store(kind, &limits);
		}
	}
	let [program, args @ ..] = command else { return 0 };
	let Ok(mut child) = Command::new(program).args(args).stdin(Stdio::piped()).spawn() else { return 127 };
	if let Some(mut stdin) = child.stdin.take() {
		// The command may not care about its input.
		let _ = stdin.write_all(&input);
	}
	child.wait().ok().and_then(|status| status.code()).unwrap_or(1)
}

/// Combine limits with those from a status line. Sessions that have been idle for a while still pass on old ones, so within
/// one period the higher percentage is the newer one.
fn merge(old: &[Limit], new: Vec<Limit>, now: i64) -> Vec<Limit> {
	/// Reset times of the same period can differ a little.
	const SAME: i64 = 10 * 60;
	let is_over = |limit: &Limit| limit.resets_at.is_none_or(|at| at <= now);
	let is_same = |a: &Limit, b: &Limit| (a.minutes, &a.name) == (b.minutes, &b.name);
	let mut merged: Vec<Limit> = new
		.into_iter()
		.map(|new| match old.iter().find(|old| is_same(old, &new)) {
			Some(old) if !is_over(old) => {
				let (old_reset, new_reset) = (old.resets_at.unwrap_or(0), new.resets_at.unwrap_or(0));
				let is_newer = new_reset > old_reset + SAME
					|| (new_reset >= old_reset - SAME && new.percent > old.percent);
				if is_newer { new } else { old.clone() }
			}
			_ => new,
		})
		.collect();
	let missing: Vec<Limit> =
		old.iter().filter(|old| !is_over(old) && !merged.iter().any(|new| is_same(old, new))).cloned().collect();
	merged.extend(missing);
	merged.sort_by_key(|limit| (limit.minutes, limit.name.is_some()));
	merged
}

fn state_dir() -> PathBuf {
	std::env::var_os("XDG_STATE_HOME").map_or_else(|| agents::home(".local/state"), PathBuf::from).join("tmuxdeck")
}

/// Where the limits of an agent are kept.
fn file(kind: Kind) -> PathBuf {
	state_dir().join(format!("{}.json", kind.command()))
}

fn load(kind: Kind) -> Option<Vec<Limit>> {
	serde_json::from_slice(&fs::read(file(kind)).ok()?).ok()
}

fn store(kind: Kind, limits: &[Limit]) {
	let path = file(kind);
	// Replace the file at once, as several status lines can write at the same time.
	let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
	let result = fs::create_dir_all(state_dir())
		.and_then(|()| fs::write(&temporary, json!(limits).to_string()))
		.and_then(|()| fs::rename(&temporary, &path));
	if let Err(error) = result {
		log::error!("Writing {} failed: {error}", path.display());
	}
}

fn modified_ms(path: &Path) -> i64 {
	fs::metadata(path)
		.and_then(|metadata| metadata.modified())
		.ok()
		.and_then(|time| time.duration_since(UNIX_EPOCH).ok())
		.map_or(0, |time| time.as_millis() as i64)
}

/// Print what is known about every installed agent, without asking them.
pub fn dump() {
	for kind in Kind::ALL.into_iter().filter(|kind| is_installed(kind.command())) {
		println!("{kind:?} {:?}", load(kind));
	}
}

impl Limit {
	fn new(minutes: u32, percent: u8, resets_at: Option<i64>) -> Self {
		// Some agents start the period with the first use. Until then its end is always the same time away.
		Self { minutes, name: None, percent, resets_at: resets_at.filter(|_| percent > 0) }
	}
}

fn known(limits: &[Limit], now: i64, asking: bool, stale: bool) -> State {
	// Past its reset, a limit is empty again, even if we have not asked since.
	let percent = |limit: &Limit| if limit.resets_at.is_some_and(|at| at <= now) { 0 } else { limit.percent };
	let fullest = limits.iter().filter(|limit| percent(limit) > 0).max_by_key(|limit| percent(limit));
	State::Known {
		meters: limits
			.iter()
			.map(|limit| Meter {
				label: limit.name.clone().unwrap_or_else(|| period(limit.minutes)),
				percent: percent(limit),
			})
			.collect(),
		reset: fullest.and_then(|limit| limit.resets_at).map(|at| remaining(at - now)),
		asking,
		stale,
	}
}

fn period(minutes: u32) -> String {
	if minutes < DAY { format!("{}h", minutes.div_ceil(HOUR)) } else { format!("{}d", minutes / DAY) }
}

/// 90 -> "2m", 7_200 -> "2h", 200_000 -> "2d"
fn remaining(seconds: i64) -> String {
	match seconds {
		..3_600 => format!("{}m", (seconds + 59) / 60),
		3_600..172_800 => format!("{}h", seconds / 3_600),
		_ => format!("{}d", seconds / 86_400),
	}
}

fn unix_time() -> i64 {
	SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |time| time.as_secs() as i64)
}

fn is_installed(command: &str) -> bool {
	std::env::var_os("PATH").is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(command).is_file()))
}

/// Ask an agent for its usage. None if that failed. Blocking.
fn read(kind: Kind) -> Option<Vec<Limit>> {
	let mut limits = match kind {
		Kind::Claude => {
			// This makes Claude Code update its cache, which says more than the text it prints. It does not use a model.
			let args = ["-p", "/usage", "--safe-mode", "--no-session-persistence", "--output-format", "json"];
			ask(kind, &args, "", |answer| (answer["type"] == "result").then_some(()))?;
			let config = std::fs::read(agents::home(".claude.json")).ok()?;
			parse_claude(&serde_json::from_slice(&config).ok()?)
		}
		Kind::Codex => {
			let requests = [
				json!({"id": 0, "method": "initialize", "params": {"clientInfo": {"name": "tmuxdeck", "version": env!("CARGO_PKG_VERSION")}}}),
				json!({"method": "initialized"}),
				json!({"id": 1, "method": "account/rateLimits/read"}),
			];
			let input: String = requests.iter().map(|request| format!("{request}\n")).collect();
			let answer = ask(kind, &["app-server"], &input, |answer| (answer["id"] == 1).then(|| answer.clone()))?;
			parse_codex(&answer)
		}
		Kind::OpenCode => {
			// Without --standalone this would leave a server running.
			let args = ["api", "experimental.usage.limits", "--standalone"];
			parse_opencode(&ask(kind, &args, "", |answer| Some(answer.clone()))?)
		}
		Kind::Agy => {
			// It would otherwise create a log file every time.
			let args = ["--log-file", "/dev/null", "usage", "--json"];
			parse_agy(&ask(kind, &args, "", |answer| Some(answer.clone()))?)
		}
	}?;
	limits.sort_by_key(|limit| (limit.minutes, limit.name.is_some()));
	Some(limits)
}

/// Run an agent's command and return the first line of JSON in its output that `find` accepts.
fn ask<T>(kind: Kind, args: &[&str], input: &str, find: impl Fn(&Value) -> Option<T>) -> Option<T> {
	let deadline = Instant::now() + TIMEOUT;
	let mut child = Command::new(kind.command())
		.args(args)
		.current_dir(agents::home(""))
		// Claude Code waits for input unless there clearly is none.
		.stdin(if input.is_empty() { Stdio::null() } else { Stdio::piped() })
		.stdout(Stdio::piped())
		.stderr(Stdio::null())
		.spawn()
		.ok()?;
	let mut stdin = child.stdin.take();
	if let Some(stdin) = &mut stdin {
		// If this fails there will be no answer either.
		let _ = stdin.write_all(input.as_bytes());
	}
	let stdout = child.stdout.take()?;
	let (sender, lines) = mpsc::channel();
	std::thread::spawn(move || {
		for line in BufReader::new(stdout).lines().map_while(Result::ok) {
			if sender.send(line).is_err() {
				break;
			}
		}
	});
	let mut found = None;
	while found.is_none()
		&& let Ok(line) = lines.recv_timeout(deadline.saturating_duration_since(Instant::now()))
	{
		found = serde_json::from_str(&line).ok().and_then(|answer| find(&answer));
	}
	// Codex exits when its input ends. Let the others finish too, so that they can clean up after themselves.
	drop(stdin);
	while matches!(child.try_wait(), Ok(None)) {
		if Instant::now() >= deadline {
			let _ = child.kill();
			let _ = child.wait();
			break;
		}
		std::thread::sleep(Duration::from_millis(50));
	}
	found
}

/// Rounded, but only 100 if the limit is really reached.
fn percent(value: &Value) -> Option<u8> {
	let value = value.as_f64()?;
	Some(if value >= 100.0 { 100 } else { value.round().clamp(0.0, 99.0) as u8 })
}

/// The answer that Claude Code caches in `~/.claude.json`. Limits for single models are left out, because its status line
/// does not have them.
fn parse_claude(config: &Value) -> Option<Vec<Limit>> {
	let utilization = config["cachedUsageUtilization"]["utilization"].as_object()?;
	let limit = |key, minutes| {
		let limit = utilization.get(key)?;
		Some(Limit::new(minutes, percent(&limit["utilization"])?, limit["resets_at"].as_str().and_then(parse_time)))
	};
	Some([limit("five_hour", 5 * HOUR), limit("seven_day", 7 * DAY)].into_iter().flatten().collect())
}

/// Limits that an agent passes to its status line command. It does not have them until it has talked to its server.
fn parse_status(kind: Kind, status: &Value) -> Option<Vec<Limit>> {
	match kind {
		Kind::Claude => {
			let limits = status["rate_limits"].as_object()?;
			let limit = |key, minutes| {
				let limit = limits.get(key)?;
				Some(Limit::new(minutes, percent(&limit["used_percentage"])?, limit["resets_at"].as_i64()))
			};
			Some([limit("five_hour", 5 * HOUR), limit("seven_day", 7 * DAY)].into_iter().flatten().collect())
		}
		Kind::Agy => {
			let quota = status["quota"].as_object()?;
			Some(quota.iter().filter_map(|(id, bucket)| agy_limit(id, bucket)).collect())
		}
		Kind::Codex | Kind::OpenCode => None,
	}
}

fn parse_codex(answer: &Value) -> Option<Vec<Limit>> {
	let result = answer["result"].as_object()?;
	let main = result.get("rateLimits")?;
	// Some models have limits of their own.
	let others = result.get("rateLimitsByLimitId").and_then(Value::as_object).into_iter().flatten();
	let others = others.map(|(_, limits)| limits).filter(|limits| limits["limitId"] != main["limitId"]);
	let limits = std::iter::once(main)
		.chain(others)
		.flat_map(|limits| [&limits["primary"], &limits["secondary"]].map(|limit| (&limits["limitName"], limit)));
	Some(
		limits
			.filter_map(|(name, limit)| {
				let minutes = limit["windowDurationMins"].as_u64()? as u32;
				Some(Limit {
					name: name.as_str().map(Into::into),
					..Limit::new(minutes, percent(&limit["usedPercent"])?, limit["resetsAt"].as_i64())
				})
			})
			.collect(),
	)
}

/// Limits in a `token_count` event that Codex writes to its rollouts after every response, with the time of the event.
fn parse_codex_event(event: &Value) -> Option<(i64, Vec<Limit>)> {
	let limits = event["payload"]["rate_limits"].as_object()?;
	let name = limits.get("limit_name").and_then(Value::as_str);
	let limit = |key| {
		let limit = limits.get(key)?;
		let minutes = limit["window_minutes"].as_u64()? as u32;
		Some(Limit {
			name: name.map(Into::into),
			..Limit::new(minutes, percent(&limit["used_percent"])?, limit["resets_at"].as_i64())
		})
	};
	Some((parse_time(event["timestamp"].as_str()?)?, ["primary", "secondary"].into_iter().filter_map(limit).collect()))
}

/// Only OpenCode Go has limits. With other providers there is no data.
fn parse_opencode(answer: &Value) -> Option<Vec<Limit>> {
	let go = &answer.as_object()?.get("data")?["go"];
	let periods = [("rolling", 5 * HOUR), ("weekly", 7 * DAY), ("monthly", 30 * DAY)];
	Some(
		periods
			.into_iter()
			.filter_map(|(key, minutes)| {
				let resets_at = go[key]["resetsAt"].as_i64().map(|ms| ms / 1_000);
				Some(Limit::new(minutes, percent(&go[key]["percent"])?, resets_at))
			})
			.collect(),
	)
}

fn parse_agy(answer: &Value) -> Option<Vec<Limit>> {
	let groups = answer["command"]["data"]["groups"].as_array()?;
	let buckets = groups.iter().filter_map(|group| group["buckets"].as_array()).flatten();
	Some(buckets.filter_map(|bucket| agy_limit(bucket["id"].as_str()?, bucket)).collect())
}

/// Antigravity has separate limits for Gemini and for models of others, like `gemini-5h` and `3p-5h`. The latter get an
/// asterisk.
fn agy_limit(id: &str, bucket: &Value) -> Option<Limit> {
	let (group, window) = id.rsplit_once('-')?;
	let minutes = match window {
		"5h" => 5 * HOUR,
		"daily" => DAY,
		"weekly" => 7 * DAY,
		"monthly" => 30 * DAY,
		_ => return None,
	};
	let used = percent(&json!((1.0 - bucket["remaining_fraction"].as_f64()?) * 100.0))?;
	Some(Limit {
		name: (group != "gemini").then(|| period(minutes) + "*"),
		..Limit::new(minutes, used, bucket["reset_time"].as_str().and_then(parse_time))
	})
}

/// Unix time of a UTC timestamp like `2026-12-17T18:50:09Z` or `2026-12-21T05:00:00.123+00:00`.
pub fn parse_time(time: &str) -> Option<i64> {
	if !time.ends_with('Z') && !time.ends_with("+00:00") {
		return None;
	}
	let number = |range: std::ops::Range<usize>| time.get(range)?.parse::<i64>().ok();
	let (year, month, day) = (number(0..4)?, number(5..7)?, number(8..10)?);
	// Count years from March, so that the leap day is the last day of a year.
	let (year, month) = if month > 2 { (year, month - 3) } else { (year - 1, month + 9) };
	let days = year * 365 + year / 4 - year / 100 + year / 400 + (month * 153 + 2) / 5 + day - 1 - 719_468;
	Some(days * 86_400 + number(11..13)? * 3_600 + number(14..16)? * 60 + number(17..19)?)
}

#[cfg(test)]
mod tests {
	use super::*;

	fn limit(minutes: u32, percent: u8, resets_at: Option<i64>) -> Limit {
		Limit { minutes, name: None, percent, resets_at }
	}

	fn named(name: &str, limit: Limit) -> Limit {
		Limit { name: Some(name.into()), ..limit }
	}

	#[test]
	fn parses_times() {
		assert_eq!(parse_time("1970-01-01T00:00:00Z"), Some(0));
		assert_eq!(parse_time("2024-02-29T12:00:00Z"), Some(1_709_208_000));
		assert_eq!(parse_time("2026-12-21T05:00:00.123+00:00"), Some(1_797_829_200));
		assert_eq!(parse_time("2026-12-21T05:00:00+02:00"), None);
		assert_eq!(parse_time("soon"), None);
	}

	#[test]
	fn reads_claude() {
		let config = json!({"cachedUsageUtilization": {"fetchedAtMs": 1_000_000, "utilization": {
			"five_hour": null,
			"seven_day": {"utilization": 9.4, "resets_at": "1970-01-02T00:00:00+00:00"},
			"limits": [{"kind": "weekly_scoped", "percent": 2, "scope": {"model": {"display_name": "Fable"}}}],
		}}});
		assert_eq!(parse_claude(&config), Some(vec![limit(7 * DAY, 9, Some(86_400))]));
		assert_eq!(parse_claude(&json!({})), None);
	}

	#[test]
	fn reads_status_lines() {
		let status = json!({"rate_limits": {"seven_day": {"used_percentage": 10, "resets_at": 9}}});
		assert_eq!(parse_status(Kind::Claude, &status), Some(vec![limit(7 * DAY, 10, Some(9))]));
		assert_eq!(parse_status(Kind::Claude, &json!({"model": {}})), None);

		let status = json!({"email": "x", "quota": {
			"3p-5h": {"remaining_fraction": 1},
			"gemini-5h": {"remaining_fraction": 1, "reset_time": "1970-01-01T05:00:00Z"},
			"gemini-weekly": {"remaining_fraction": 0.13, "reset_time": "1970-01-01T00:01:00Z"},
		}});
		let expected = vec![named("5h*", limit(300, 0, None)), limit(300, 0, None), limit(10_080, 87, Some(60))];
		assert_eq!(parse_status(Kind::Agy, &status), Some(expected));
		assert_eq!(parse_status(Kind::Agy, &json!({"quota": null})), None);
	}

	#[test]
	fn merges_limits_of_several_sessions() {
		let merged = |old, new| merge(&[old], vec![new], 1_000).remove(0).percent;
		let (reset, next) = (Some(5_000), Some(50_000));
		assert_eq!(merged(limit(300, 20, reset), limit(300, 10, reset)), 20, "an idle session");
		assert_eq!(merged(limit(300, 20, reset), limit(300, 30, Some(4_999))), 30);
		assert_eq!(merged(limit(300, 20, reset), limit(300, 3, next)), 3, "the next period");
		assert_eq!(merged(limit(300, 20, next), limit(300, 90, reset)), 20, "the previous period");
		assert_eq!(merged(limit(300, 20, reset), limit(300, 0, None)), 20);
		assert_eq!(merged(limit(300, 20, Some(900)), limit(300, 0, None)), 0, "period is over");

		let old = [limit(300, 20, Some(900)), limit(10_080, 40, reset)];
		assert_eq!(merge(&old, vec![], 1_000), [limit(10_080, 40, reset)]);
		let new = vec![named("5h*", limit(300, 1, reset)), limit(300, 2, reset)];
		assert_eq!(merge(&old, new.clone(), 1_000), [new[1].clone(), new[0].clone(), old[1].clone()]);
	}

	#[test]
	fn reads_codex() {
		let main = json!({"limitId": "codex",
			"primary": {"usedPercent": 6, "windowDurationMins": 300, "resetsAt": 5},
			"secondary": {"usedPercent": 49, "windowDurationMins": 10080, "resetsAt": 7}});
		let other = json!({"limitId": "other", "limitName": "Spark", "primary": {"usedPercent": 1, "windowDurationMins": 1440}, "secondary": null});
		let answer = json!({"id": 1, "result": {"rateLimits": main, "rateLimitsByLimitId": {"codex": main, "other": other}}});
		let expected = vec![limit(300, 6, Some(5)), limit(10_080, 49, Some(7)), named("Spark", limit(1_440, 1, None))];
		assert_eq!(parse_codex(&answer), Some(expected));
		assert_eq!(parse_codex(&json!({"id": 1, "error": {"message": "not logged in"}})), None);
	}

	#[test]
	fn reads_rollouts() {
		let path = std::env::temp_dir().join(format!("tmuxdeck-usage-{}.jsonl", std::process::id()));
		let event = |percent: f64| {
			json!({"timestamp": "1970-01-01T00:01:00.000Z", "payload": {"type": "token_count", "rate_limits": {
				"limit_id": "codex", "limit_name": null, "secondary": null,
				"primary": {"used_percent": percent, "window_minutes": 300, "resets_at": 5}}}})
		};
		let mut tail = Tail::default();
		fs::write(&path, format!("{}\n{}\n{{}}\n", event(3.0), event(8.0))).unwrap();
		assert_eq!(codex_limits(&path, &mut tail), Some((60, vec![limit(300, 8, Some(5))])));
		assert_eq!(codex_limits(&path, &mut tail), None, "nothing new");
		fs::remove_file(path).unwrap();
	}

	#[test]
	fn reads_opencode() {
		let meter = |percent| json!({"percent": percent, "limited": false, "resetsAt": 9_000});
		let answer = json!({"data": {"go": {"rolling": meter(0), "weekly": meter(5), "monthly": meter(20)}}});
		let expected = vec![limit(300, 0, None), limit(10_080, 5, Some(9)), limit(43_200, 20, Some(9))];
		assert_eq!(parse_opencode(&answer), Some(expected));
		assert_eq!(parse_opencode(&json!({"data": null})), Some(vec![]));
		assert_eq!(parse_opencode(&json!({"error": "x"})), None);
	}

	#[test]
	fn reads_agy() {
		let answer = json!({"command": {"data": {"groups": [
			{"buckets": [{"id": "gemini-weekly", "remaining_fraction": 0.1303, "reset_time": "1970-01-01T00:01:00Z"}]},
			{"buckets": [{"id": "3p-5h", "remaining_fraction": 0.001}, {"id": "3p-5h", "remaining_fraction": 0}]},
		]}}});
		let expected =
			vec![limit(10_080, 87, Some(60)), named("5h*", limit(300, 99, None)), named("5h*", limit(300, 100, None))];
		assert_eq!(parse_agy(&answer), Some(expected));
	}

	#[test]
	fn empties_limits_after_their_reset() {
		let limits = [limit(300, 90, Some(100)), limit(10_080, 40, Some(8_000))];
		let shown = |now| match known(&limits, now, false, false) {
			State::Known { meters, reset, .. } => (meters.iter().map(|m| m.percent).collect::<Vec<_>>(), reset),
			_ => unreachable!(),
		};
		assert_eq!(shown(0), (vec![90, 40], Some("2m".into())));
		assert_eq!(shown(100), (vec![0, 40], Some("2h".into())));
		assert_eq!(shown(8_000), (vec![0, 0], None));
	}

	#[test]
	fn names_periods() {
		assert_eq!([300, 1_440, 10_080, 43_200].map(period), ["5h", "1d", "7d", "30d"]);
	}
}
