# GSD Autopilot — Zellij WASM Plugin

> Captured from Claude Code session `9193f8fd-cb20-4cc3-8047-af2441765653` (digital-chronos-ops project)

## Problem

When running GSD workflows in Claude Code, each phase ends with a handoff instruction:

```
## Next Up
**Phase X: Name** — description
`/clear` then:
`/gsd-execute-phase X`
```

Plus a machine-readable `.planning/HANDOFF.json`. Currently you have to manually copy/paste `/clear` then the next command. This tool automates that.

## Decision Log

1. **Started** exploring TypeScript external process (like the tmux-based `claude_code_agent_farm`)
2. **Rejected TypeScript** — every solution needed a separate visible pane to host the watcher. Awkward UX.
3. **Pivoted to Rust WASM plugin** — runs inside Zellij's process, invisible, native pane event access, no extra pane needed. Similar pattern to `zellij_forgot.wasm` already in Raul's config.

## Architecture (revised)

**Key insight**: Plugin must run as a **hidden background process** (`hide_self()`) to avoid stealing focus. Toggle via `pipe` messages, not `LaunchOrFocusPlugin`.

```
+-------------------------------------------------------+
|                    Zellij Process                      |
|                                                       |
|  +--------------------------------------------------+ |
|  |    gsd-autopilot.wasm (hidden background plugin) | |
|  |                                                  | |
|  |  Loads at startup via layout, calls hide_self()  | |
|  |  Subscribes to PaneUpdate to track focused pane  | |
|  |                                                  | |
|  |  Toggle: Alt+g -> pipe message -> toggle on/off  | |
|  |                                                  | |
|  |  +------------------+  +----------------------+  | |
|  |  | ScreenDetector   |  | FileDetector         |  | |
|  |  | (PRIMARY)        |  | (SECONDARY)          |  | |
|  |  |                  |  |                      |  | |
|  |  | get_pane_        |  | run_command(cat)     |  | |
|  |  | scrollback()     |  | on HANDOFF.json      |  | |
|  |  | every 2s         |  | every 2s             |  | |
|  |  |                  |  |                      |  | |
|  |  | Covers ~18 GSD   |  | Only covers          |  | |
|  |  | workflows that   |  | pause-work           |  | |
|  |  | print "Next Up"  |  | scenario             |  | |
|  |  +--------+---------+  +-----------+----------+  | |
|  |           |                        |              | |
|  |           v                        v              | |
|  |  +--------------------------------------------+   | |
|  |  |         State Machine                      |   | |
|  |  |                                            |   | |
|  |  |  dormant -> watching -> clearing ->        |   | |
|  |  |  sending -> watching                       |   | |
|  |  |                                            |   | |
|  |  |  Dedup: ignore same command within 5s      |   | |
|  |  +---------------------+----------------------+   | |
|  |                        |                          | |
|  |                        v                          | |
|  |  write_chars_to_pane_id("/clear\n", target)       | |
|  |  wait 3s ->                                       | |
|  |  write_chars_to_pane_id("/gsd-...\n", target)     | |
|  |                        |                          | |
|  |  pipe to zjstatus:     |                          | |
|  |  "zjstatus::notify::GSD > Sent /gsd-..."          | |
|  +--------------------------------------------------+ |
|                                                       |
|  +----------+  +----------+  +----------+             |
|  | Editor   |  | Claude   |  | Other    |             |
|  | (nvim)   |  | Code <---+  | panes    |             |
|  |          |  | (target) |  |          |             |
|  +----------+  +----------+  +----------+             |
+-------------------------------------------------------+
```

### Components

| Component | Purpose | Mechanism |
|---|---|---|
| **ScreenDetector** | Watch Claude Code pane output for GSD handoff patterns | `get_pane_scrollback(pane_id, false)` polled every 2s via `Timer` |
| **FileDetector** | Watch `.planning/HANDOFF.json` for structured handoff data | `run_command(&["cat", path])` polled every 2s via `Timer` |
| **State Machine** | Coordinate detection, dedup, and command sequencing | Internal state enum |
| **ZellijSender** | Send commands to Claude Code pane | `write_chars_to_pane_id(chars, pane_id)` API |

### Why Both Detectors?

- **ScreenDetector** (PRIMARY): Catches the "Next Up" handoff printed by ~18 GSD workflows (execute-phase, plan-phase, discuss-phase, progress, verify-work, etc.). This is where most handoffs happen.
- **FileDetector** (SECONDARY): Catches `/gsd-pause-work` handoffs where HANDOFF.json is written. Only 2 workflows create this file.
- **Dedup**: If both fire within 5s for same command, second is ignored
- Running both simultaneously — ScreenDetector is the workhorse, FileDetector is a bonus

## Plugin States & Behavior

```
  load() -> hide_self()
  subscribe PaneUpdate (always, for focus tracking)

                  pipe "toggle"
                      |
                      v
    +----------+   toggle   +--------------+
    | DORMANT  |<---------->|   WATCHING   |
    |          |   toggle   |              |
    | focus    |            | focus track Y|
    | track Y  |            | poll timer Y |
    | no timer |            | zjstatus:    |
    | no notif |            | "* Active"   |
    +----------+            +------+-------+
                                   |
                          handoff detected
                                   |
                                   v
                            +--------------+
                            |  CLEARING    |
                            |              |
                            | write "/clear"|
                            | start 3s     |
                            | timer        |
                            | zjstatus:    |
                            | "> Clearing" |
                            +------+-------+
                                   |
                              timer fires
                                   |
                                   v
                            +--------------+
                            |  SENDING     |
                            |              |
                            | write cmd    |
                            | zjstatus:    |
                            | "> Sent      |
                            |  /gsd-..."   |
                            +------+-------+
                                   |
                              500ms delay
                                   |
                                   v
                            back to WATCHING
                            zjstatus: "* Active"
```

### Edge Cases

- **Toggle while CLEARING/SENDING** -> aborts, returns to DORMANT
- **Target pane closes** (detected via PaneUpdate) -> auto-returns to DORMANT, clears notification
- **Multiple handoffs queued** -> processes one at a time, FIFO
- **No focused terminal pane** when toggling on -> stay DORMANT, notify "No target pane"

## Status Line Integration

Uses **zjstatus notifications** (already configured in Raul's Zellij config):

- `notification_format_unread` template already exists
- `{notifications}` slot is in `format_center`
- Plugin sends notification strings, zjstatus displays them

Flow:
- **Alt+g to activate** -> zjstatus shows `GSD Autopilot * Active` in center bar
- **Detects a handoff** -> briefly shows `GSD Autopilot > Sending /gsd-execute-phase 5`
- **Command sent** -> returns to `GSD Autopilot * Active`
- **Alt+g to deactivate** -> notification clears

## UX

- **Trigger**: `Alt+g` sends pipe message to toggle autopilot on/off
- **Target pane**: Automatically tracks the last focused non-plugin terminal pane via `PaneUpdate` events
- **No arguments needed** — plugin knows which pane is focused because it continuously tracks focus
- **No visible process** — runs hidden inside Zellij (`hide_self()`), never takes focus
- **Logs**: Via `run_command` to append to `~/.local/share/gsd-autopilot/autopilot.log`

### Zellij Config

**Plugin loading** (in layout or `load_plugins` block — loaded once at session start):
```kdl
pane {
    plugin location="file:~/.config/zellij/plugins/gsd-autopilot.wasm" {
        // Plugin auto-hides on load
    }
}
```

**Keybinding** (sends pipe message, does NOT steal focus):
```kdl
bind "Alt g" {
    MessagePlugin "gsd-autopilot" {
        name "toggle"
    }
}
```

Alternative: load via `shared_except` keybind that pipes:
```kdl
bind "Alt g" {
    Run "zellij" "pipe" "gsd-autopilot::toggle" {
        // broadcasts to all plugins; gsd-autopilot picks it up
    }
}
```

## GSD Patterns to Detect

### Screen patterns (regex)

```
## Next Up
/clear
/gsd-discuss-phase <N>
/gsd-research-phase <N>
/gsd-plan-phase <N>
/gsd-execute-phase <N>
/gsd-next
```

### HANDOFF.json Schema (verified)

Created by `/gsd-pause-work`, consumed by `/gsd-resume-work`. One-shot artifact (deleted after resume).

```json
{
  "version": "1.0",
  "timestamp": "2026-04-06T12:00:00Z",
  "phase": "5",
  "phase_name": "Deploy Infrastructure",
  "phase_dir": ".planning/phases/05-deploy-infrastructure",
  "plan": 1,
  "task": 3,
  "total_tasks": 5,
  "status": "paused",
  "completed_tasks": [
    { "id": 1, "name": "Setup VPC", "status": "done", "commit": "abc1234" }
  ],
  "remaining_tasks": [
    { "id": 4, "name": "Configure DNS", "status": "not_started" }
  ],
  "blockers": [],
  "human_actions_pending": [],
  "decisions": [],
  "uncommitted_files": [],
  "next_action": "/gsd-execute-phase 5",
  "context_notes": "Was mid-way through task 3..."
}
```

**Key fields for autopilot:**
- `next_action` — the command to send (primary)
- `status` — always `"paused"` when file exists
- `phase` / `phase_name` — for status display

## Tech Stack

- **Language**: Rust
- **Plugin SDK**: `zellij-tile` crate
- **Target**: WASM (`.wasm` file)
- **Build**: `cargo build --release --target wasm32-wasip1` (or similar)

## Resolved Questions

### 1. File detection mechanism
**Answer**: `run_command(&["cat", ".planning/HANDOFF.json"], context)` every 2s via `set_timeout(2.0)`.
- Async — result arrives via `Event::RunCommandResult(exit_code, stdout, stderr, context)`
- Use `context` map to tag requests: `{"source": "file_detector"}`
- If exit_code != 0 (file doesn't exist), silently ignore

### 2. HANDOFF.json schema
**Answer**: See schema above. Key field: `next_action` contains the command string.

### 3. Screen detection — no ANSI needed
**Answer**: `get_pane_scrollback(pane_id, false)` returns `PaneContents { viewport: Vec<String> }` as **plain text** (no ANSI codes). Regex matching works directly on viewport lines.
- Alternative: `PaneRenderReportWithAnsi` for ANSI variant, but not needed
- Polling via timer, not event-driven (no streaming pane output event exists)

### 4. Plugin permissions
**Answer**: Six permissions required:
```rust
request_permission(&[
    PermissionType::ReadApplicationState,          // subscribe to PaneUpdate, get pane info
    PermissionType::ChangeApplicationState,        // hide_self()
    PermissionType::RunCommands,                   // run_command for cat HANDOFF.json
    PermissionType::WriteToStdin,                  // write_chars_to_pane_id for sending commands
    PermissionType::ReadPaneContents,              // get_pane_scrollback for screen detection
    PermissionType::MessageAndLaunchOtherPlugins,  // pipe to zjstatus for notifications
]);
```

### 5. Build target & toolchain
**Answer**: `wasm32-wasip1` target. Cargo config:
```toml
# .cargo/config.toml
[build]
target = "wasm32-wasip1"
```
Build: `cargo build --release`
Output: `target/wasm32-wasip1/release/gsd_autopilot.wasm`

### 6. Install workflow
**Answer**: Copy `.wasm` to dotfiles plugin directory, GNU Stow handles symlink:
```bash
cp target/wasm32-wasip1/release/gsd_autopilot.wasm \
   ~/dotfiles/tools/.config/zellij/plugins/gsd-autopilot.wasm
# stow already links ~/.config/zellij/plugins/ -> dotfiles
```

## Implementation Spec

### Project Structure

```
gsd-autopilot/
├── PLAN.md
├── Cargo.toml
├── .cargo/
│   └── config.toml          # wasm32-wasip1 target
├── src/
│   └── main.rs              # single file to start (split later if needed)
├── Makefile                  # build + install shortcuts
└── README.md                 # usage instructions
```

### Cargo.toml

```toml
[package]
name = "gsd-autopilot"
version = "0.1.0"
edition = "2021"

[dependencies]
zellij-tile = "0.44.0"
serde = { version = "1", features = ["derive"] }
serde_json = "1"
# Note: skip regex crate initially — use simple string contains/find
# regex = "1"  # add later if string matching is insufficient

[profile.release]
opt-level = "s"       # optimize for size
lto = true
strip = true
```

### Core Types

```rust
#[derive(Default, PartialEq, Clone)]
enum PluginState {
    #[default]
    Dormant,
    Watching,
    Clearing { command: String },
    Sending  { command: String },
}

#[derive(Default)]
struct GsdAutopilot {
    state: PluginState,
    target_pane: Option<PaneId>,       // last focused non-plugin terminal pane
    target_cwd: Option<PathBuf>,       // CWD of target pane (for HANDOFF.json path)
    last_command: Option<String>,      // for dedup
    last_command_tick: u64,            // tick count when last command was sent
    tick_count: u64,                   // incremented each timer tick (2s intervals)
}
```

### Event Flow (update function)

```
Event::PaneUpdate(manifest)  [ALWAYS subscribed]
  └── scan all panes for focused non-plugin terminal pane
  └── update self.target_pane and self.target_cwd
  └── if state != Dormant && target pane gone -> transition to Dormant

Event::Timer(elapsed)  [only ticking when state != Dormant]
  ├── state == Watching
  │   ├── get_pane_scrollback(target_pane) -> check screen patterns
  │   ├── run_command(cat {cwd}/.planning/HANDOFF.json) -> check file
  │   └── increment tick_count
  ├── state == Clearing
  │   └── after 3s (tick_count delta): transition to Sending, write command
  └── state == Sending
      └── after 500ms: transition back to Watching

Event::RunCommandResult(exit, stdout, stderr, ctx)
  └── ctx["source"] == "file_detector" && exit == Some(0)
      └── parse JSON, extract next_action
      └── if new command detected -> transition to Clearing

PipeMessage(name="toggle", ...)
  └── if Dormant && target_pane exists -> start Watching, set_timeout(2.0), notify zjstatus
  └── if Watching/Clearing/Sending -> cancel, transition to Dormant, clear notification
  └── if Dormant && no target_pane -> notify "No target pane found"
```

### Detection Logic

**Screen detector** — scan last 30 viewport lines bottom-up:
```rust
fn detect_screen_handoff(viewport: &[String]) -> Option<String> {
    // GSD workflows print "▶ Next Up" followed by the command on a subsequent line
    // Look for `/gsd-*` or `/clear` patterns in last 30 lines
    let gsd_pattern = Regex::new(
        r"/(gsd-(?:execute|plan|discuss|research)-phase\s+[\d.]+|gsd-next|gsd-verify-work|gsd-complete-milestone|clear)"
    ).unwrap();

    let search_lines = &viewport[viewport.len().saturating_sub(30)..];
    let mut found_next_up = false;
    let mut commands: Vec<String> = Vec::new();

    for line in search_lines {
        if line.contains("Next Up") || line.contains("▶") {
            found_next_up = true;
        }
        if found_next_up {
            if let Some(m) = gsd_pattern.find(line) {
                commands.push(m.as_str().to_string());
            }
        }
    }

    // Extract the command sequence: typically "/clear" then "/gsd-execute-phase N"
    // Return just the GSD command (we always prepend /clear ourselves)
    commands.into_iter().find(|c| c.starts_with("/gsd-"))
}
```

**File detector** — parse JSON from stdout:
```rust
fn detect_file_handoff(stdout: &[u8]) -> Option<String> {
    let json: serde_json::Value = serde_json::from_slice(stdout).ok()?;
    if json.get("status")?.as_str()? != "paused" {
        return None;
    }
    let next = json.get("next_action")?.as_str()?;
    if next.starts_with("/gsd-") {
        Some(next.to_string())
    } else {
        None
    }
}
```

### zjstatus Notification Helper

```rust
fn notify_zjstatus(message: &str) {
    pipe_message_to_plugin(MessageToPlugin {
        plugin_url: None,  // broadcast to all plugins
        destination_plugin_id: None,
        plugin_config: BTreeMap::new(),
        message_name: "zjstatus".to_string(),
        message_payload: Some(format!("zjstatus::notify::GSD Autopilot {}", message)),
        message_args: BTreeMap::new(),
        new_plugin_args: None,
        floating_pane_coordinates: None,
    });
}

// Usage:
// notify_zjstatus("⚡ Active");
// notify_zjstatus("→ Clearing");
// notify_zjstatus("→ Sent /gsd-execute-phase 5");
// notify_zjstatus("⏸ Paused");
```

### Command Sending Sequence

When a handoff is detected:
1. Check dedup: if `command == last_command && tick_count - last_command_tick < 3`, skip
2. `notify_zjstatus("→ Clearing")`
3. `write_chars_to_pane_id("/clear\n", target_pane)` — clear Claude Code context
4. Transition to `Clearing { command }`, wait 3 seconds (timer)
5. `notify_zjstatus(&format!("→ Sent {}", command))`
6. `write_chars_to_pane_id(&format!("{}\n", command), target_pane)` — send the GSD command
7. Transition to `Sending`, wait 500ms
8. Return to `Watching`, `notify_zjstatus("⚡ Active")`
9. Update `last_command` and `last_command_tick` for dedup

### Makefile

```makefile
.PHONY: build install clean

build:
	cargo build --release

install: build
	cp target/wasm32-wasip1/release/gsd_autopilot.wasm \
		~/dotfiles/tools/.config/zellij/plugins/gsd-autopilot.wasm

clean:
	cargo clean
```

### Zellij Config Addition

```kdl
// In shared_except "normal" "locked" block:
bind "Alt g" {
    LaunchOrFocusPlugin "file:~/.config/zellij/plugins/gsd-autopilot.wasm" {
        floating true
        move_to_focused_tab true
    }
}
```

## Resolved Questions (batch 2)

### 1. CWD for run_command
**Answer**: Use `run_command_with_env_variables_and_cwd()` with CWD from `get_pane_cwd(target_pane)`. The plugin's own CWD won't match the target pane's project directory.

### 2. zjstatus notification API
**Answer**: Pipe protocol. Broadcast via `pipe_message_to_plugin` with payload `"zjstatus::notify::MESSAGE"`. Requires `MessageAndLaunchOtherPlugins` permission. Messages must not contain newlines or `::`.

### 3. Focus tracking (formerly LaunchOrFocusPlugin problem)
**Answer**: **Don't use LaunchOrFocusPlugin.** Run as hidden background plugin (`hide_self()` in `load()`). Track focused pane continuously via `PaneUpdate` events. Toggle via `pipe` message from keybinding. The plugin never steals focus.

### 4. HANDOFF.json vs screen handoff coverage
**Answer**:
- **HANDOFF.json**: Only created by `pause-work` (2 workflows). Contains structured `next_action` field.
- **Screen "Next Up"**: Printed by ~18 workflows (execute-phase, plan-phase, discuss-phase, progress, verify-work, etc.). This is the **primary handoff mechanism**.
- **`gsd-autonomous`**: Chains phases via `Skill()` calls internally — doesn't write either. Autopilot is for manual multi-phase workflows, not autonomous mode.

## Open Questions (remaining)

1. **MessagePlugin keybinding syntax**: Need to verify exact KDL syntax for `bind "Alt g" { MessagePlugin ... }` — may need to use `Run "zellij" "pipe" ...` as fallback.
2. **Plugin load strategy**: Should the plugin be embedded in every layout, or loaded once via `load_plugins` config block? Need to check if `load_plugins` exists in Zellij.
3. **Regex compilation**: Does `regex` crate work in WASM? May need to check alternatives or use simple string matching instead.
4. **Testing strategy**: How to test a Zellij WASM plugin? Manual testing in a live session, or is there a mock/test harness?

## Build Phases (incremental)

### Phase 1: Skeleton — hidden plugin that toggles via pipe
- `cargo init`, Cargo.toml, `.cargo/config.toml`
- Implement `ZellijPlugin` trait: `load()` calls `hide_self()`
- Subscribe to `PaneUpdate`, track focused pane
- Handle `pipe("toggle")` — print to log / zjstatus notification
- Build, install, test keybinding
- **Goal**: Verify plugin loads, hides, receives pipe, tracks focus

### Phase 2: Screen detector
- Add `Timer` subscription, poll every 2s
- Call `get_pane_scrollback()` on target pane
- Simple string matching for GSD handoff patterns in viewport
- Log detected commands
- **Goal**: Detect "Next Up" blocks in Claude Code pane output

### Phase 3: Command sender
- Implement state machine: Watching -> Clearing -> Sending -> Watching
- `write_chars_to_pane_id("/clear\n")` then wait 3s then send command
- Dedup logic (ignore same command within 5s)
- zjstatus notifications for each state transition
- **Goal**: Full autopilot loop — detect handoff, clear, send next command

### Phase 4: File detector
- Add `run_command` polling for HANDOFF.json
- Parse JSON, extract `next_action`
- Integrate with existing state machine and dedup
- **Goal**: Also detect pause-work handoffs

### Phase 5: Polish
- Error handling, edge cases
- Logging to file
- README with install instructions
- Add to dotfiles repo

## Prior Art / References

- `zellij_forgot.wasm` — already in Raul's config, similar invisible plugin pattern
- `claude_code_agent_farm` by Dicklesworthstone — tmux-based orchestration (inspiration)
- `oh-my-claudecode` / `oh-my-claude-sisyphus` — tmux multi-agent (npm)
- `autoclaude` by henryaj — Go, tmux pane monitor
- GSD 2.0 headless auto-runner (`/gsd auto`) — built-in but different approach

## Session Context

- **Original session**: `9193f8fd-cb20-4cc3-8047-af2441765653`
- **Project**: digital-chronos-ops
- **Date**: ~April 2026
- **Status**: Design phase — architecture + state machine approved, file detection mechanism next
