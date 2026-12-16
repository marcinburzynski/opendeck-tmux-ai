# tmux deck

An [OpenDeck](https://github.com/nekename/OpenDeck) plugin for Linux that shows your tmux windows on Stream Deck keys,
along with the AI agents running in them.

- Each key shows one tmux window. Windows are ordered by creation, so keys do not move around while a window lives.
- Pressing a key makes that window the current one in its session.
- The windows you are looking at right now have a blue frame.
- With more windows than keys, the last key flips through pages.

Windows that run Claude Code, Codex, OpenCode or Antigravity CLI (`agy`) show the shortened title of the agent's chat (the
project directory until the chat has one), along with the agent's logo, its context usage
(tokens used / context window) and its status:

| Icon | Status |
|---|---|
| Moon | Idle |
| Green play button | Running |
| Green branches with a number | Running with that many subagents |
| Blinking amber question mark | Waiting for your answer or permission |

If a window has several agents in split panes, the key shows the one that needs you most.

## Install

Needs tmux and a Rust toolchain.

```sh
./install.sh
```

Restart OpenDeck, then drag **tmux › tmux window** onto every key you want to use.

## How it works

Twice a second the plugin lists tmux panes, looks for an agent in each pane's process tree, and reads the state the agent
already keeps on disk. It never writes to the agents' files and needs no hooks or settings in them.

| Agent | Source |
|---|---|
| Claude Code | `~/.claude/sessions/<pid>.json`, session transcript, subagent metadata |
| Codex | Rollout files that the terminal process or the Codex daemon has open, `session_index.jsonl`; terminal title for approval prompts and to find chats in the daemon |
| OpenCode | `opencode.db`; session from the terminal title; pane text for permission prompts |
| Antigravity | Conversation databases the process has open |

These are internal formats, so an agent update can break its reader. A key then loses its status icon or token count.
`tmuxdeck --dump` prints what the plugin currently sees. Claude Code does not store its context window size; it is
derived from the model name in `src/agents/claude.rs`.

## Development

`cargo test` runs the tests. `TMUXDECK_PREVIEW=<dir> cargo test preview` writes sample key images.
`TMUXDECK_SOCKET=<name>` makes the plugin use another tmux server (`tmux -L <name>`).

## Credits

Logos come from [Lobe Icons](https://github.com/lobehub/lobe-icons) (MIT) and are trademarks of their owners.
The font is [DejaVu Sans](https://dejavu-fonts.github.io/License.html).
