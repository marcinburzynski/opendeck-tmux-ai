# tmux deck

An [OpenDeck](https://github.com/nekename/OpenDeck) plugin for Linux that shows your tmux windows on Stream Deck keys,
along with the AI agents running in them.

- Each key shows one tmux window. Windows are ordered by creation, so keys do not move around while a window lives.
- Pressing a key makes that window the current one in its session.
- The windows you are looking at right now have a blue frame.
- With more windows than keys, the last key flips through pages.
- Keys without a window show a quiet starry sky: a few stars twinkle, and a shooting star passes about every 45 seconds.
  The sky is procedurally generated, new on every start, and its star bands run on from key to key. It stands still while
  an agent is waiting for you.

Windows that run Claude Code, Codex, OpenCode or Antigravity CLI (`agy`) show the shortened title of the agent's chat (the
project directory until the chat has one), along with the agent's logo, its context usage
(tokens used / context window) and its status:

| Icon | Status |
|---|---|
| Moon | Idle |
| Green play button | Running |
| Green branches with a number | Running with that many subagents |
| Blinking amber question mark | Waiting for your answer or permission |

A cyan badge on the logo, like `>2`, counts the shell commands that the agent has running in the background. Commands that
the agent is waiting for do not count.

If a window has several agents in split panes, the key shows the one that needs you most.

Windows that run Neovim show the Git branch it is on and how many lines were added and removed since `HEAD`, staged or
not. Untracked files are not counted. The repository is the one of Neovim's working directory, so it follows `:cd`.
Outside a repository, the key shows the directory. If a window has both an agent and Neovim, the key shows the agent.

### Usage limits

The **agent usage** action shows how much of its usage limits an agent has used up:

- There is a ring for every limit of the agent: 5 hours, daily, weekly or monthly. A closed ring is a limit that is used up.
  Rings turn amber at 60% and red at 85%.
- Below the rings are the percentages, from the outer ring to the inner one. Agents do not tell how many tokens fit in a
  limit. For Antigravity, an asterisk marks the limits of models other than Gemini.
- Below the logo is the time until the fullest limit resets.

Each key shows another agent, in the order Claude Code, Codex, OpenCode, Antigravity. Agents that are not installed are
left out. With fewer keys than agents, pressing a key shows the next agents, so one key is enough for all of them.

Limits change when an agent reports new ones while you use it. Nothing is read on a timer, so use in other places, such as
another computer, does not show until then. Pressing a key asks its agent right away. Rings are grey if that failed.
OpenCode only has limits with OpenCode Go.

## Install

Needs tmux and a Rust toolchain.

```sh
./install.sh
```

Restart OpenDeck, then drag **tmux › tmux window** onto every key you want to use for windows, and
**tmux › agent usage** onto one key per agent.

### Status lines

Claude Code and Antigravity only tell their usage limits to their status line command. Without this step, their limits are
only updated when you press their key.

In `~/.claude/settings.json`, with your home directory instead of `~`:

```json
"statusLine": {
  "type": "command",
  "command": "~/.config/opendeck/plugins/me.burza.tmuxdeck.sdPlugin/bin/tmuxdeck --status-line claude"
}
```

In `~/.gemini/antigravity-cli/settings.json`, where `stack_with_default` keeps the built-in status line:

```json
"statusLine": {
  "type": "command",
  "command": "~/.config/opendeck/plugins/me.burza.tmuxdeck.sdPlugin/bin/tmuxdeck --status-line agy",
  "stack_with_default": true
}
```

If you already have a status line command, put it at the end, like `tmuxdeck --status-line claude bash my-status-line.sh`.
It gets the same input and is shown as before. Undo this before you remove the plugin.

## How it works

Twice a second the plugin lists tmux panes, looks for an agent in each pane's process tree, and reads the state the agent
already keeps on disk. It never writes to the agents' files and needs no hooks or settings in them.

To save CPU time, Git is only asked what changed in a repository after one of its tracked files, its index or its `HEAD`
changed, at most every 2 seconds. The plugin watches the directories that have tracked files in them. In case that misses
something, Git is asked every 30 seconds anyway.

Usage limits come from the agents as well, but those of Claude Code and Antigravity need a status line command, see below.

| Agent | Source |
|---|---|
| Claude Code | `~/.claude/sessions/<pid>.json`, session transcript, subagent metadata; for a background session, the session file of its own process or `~/.claude/jobs/<id>/state.json`; background commands from child processes and their task IDs in the transcript |
| Codex | Rollout files that the terminal process or the Codex daemon has open, `session_index.jsonl`; terminal title for approval prompts and to find chats in the daemon; background commands from child processes with the chat's `CODEX_THREAD_ID` |
| OpenCode | `opencode.db`; session from the terminal title; pane text for permission prompts; background commands from the `job` table |
| Antigravity | Conversation databases the process has open; background commands from child processes with the chat's `ANTIGRAVITY_CONVERSATION_ID` |

| Agent | Usage limits are updated | When a key is pressed |
|---|---|---|
| Claude Code | By its status line | `claude -p /usage`, which updates `cachedUsageUtilization` in `~/.claude.json` |
| Codex | When it writes them to a rollout file, after every response | `account/rateLimits/read` request to `codex app-server` |
| OpenCode | When `opencode.db` says that a session has finished its turn, by running the command on the right | `opencode api experimental.usage.limits --standalone` |
| Antigravity | By its status line | `agy usage --json` |

These commands contact the agents' servers and may update the agents' own files. They do not use a model, so they do not
count towards the limits. They must be on OpenDeck's `PATH`. The last known limits are kept in `~/.local/state/tmuxdeck`.

These are internal formats, so an agent update can break its reader. A key then loses its status icon or token count.
`tmuxdeck --dump` prints what the plugin currently sees. Claude Code does not store its context window size; it is
derived from the model name in `src/agents/claude.rs`.

## Development

`cargo test` runs the tests. `TMUXDECK_PREVIEW=<dir> cargo test preview` writes sample key images.
`TMUXDECK_SOCKET=<name>` makes the plugin use another tmux server (`tmux -L <name>`).

## Credits

Logos come from [Lobe Icons](https://github.com/lobehub/lobe-icons) (MIT) and are trademarks of their owners.
The Neovim logo is by Jason Long ([CC BY 3.0](https://creativecommons.org/licenses/by/3.0/)), simplified.
The font is [DejaVu Sans](https://dejavu-fonts.github.io/License.html).
