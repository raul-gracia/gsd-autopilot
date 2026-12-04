use std::collections::BTreeMap;
use std::path::PathBuf;
use zellij_tile::prelude::*;

// --- State types ---

#[derive(Default, Clone, PartialEq)]
enum PluginState {
    #[default]
    Dormant,
    Watching,
    Clearing {
        command: String,
        started_tick: u64,
    },
    Sending {
        command: String,
        started_tick: u64,
    },
}

impl PluginState {
    fn label(&self) -> String {
        match self {
            PluginState::Dormant => "DORMANT".to_string(),
            PluginState::Watching => "WATCHING".to_string(),
            PluginState::Clearing { command, .. } => format!("CLEARING → {}", command),
            PluginState::Sending { command, .. } => format!("SENDING → {}", command),
        }
    }
}

#[derive(Default)]
struct GsdAutopilot {
    state: PluginState,
    target_pane: Option<PaneId>,
    target_cwd: Option<PathBuf>,
    last_command: Option<String>,
    last_command_tick: u64,
    tick_count: u64,
    permissions_granted: bool,
    hidden: bool,
    pending_toggle: bool, // queue toggle if received before permissions granted
    status_message: String,
    show_ticks_remaining: u64, // how many ticks to stay visible
}

register_plugin!(GsdAutopilot);

// --- Constants ---

const POLL_INTERVAL_SECS: f64 = 2.0;
const CLEAR_WAIT_TICKS: u64 = 2;
const SEND_WAIT_TICKS: u64 = 1;
const DEDUP_TICKS: u64 = 1800; // ~1h — a phase can run for a long time before new output arrives
const FLASH_TICKS: u64 = 2; // show status for ~4 seconds then hide

// --- Plugin implementation ---

impl ZellijPlugin for GsdAutopilot {
    fn load(&mut self, _configuration: BTreeMap<String, String>) {
        request_permission(&[
            PermissionType::ReadApplicationState,
            PermissionType::ChangeApplicationState,
            PermissionType::RunCommands,
            PermissionType::WriteToStdin,
            PermissionType::ReadPaneContents,
            PermissionType::MessageAndLaunchOtherPlugins,
        ]);

        subscribe(&[
            EventType::PaneUpdate,
            EventType::Timer,
            EventType::RunCommandResult,
            EventType::PermissionRequestResult,
        ]);

        self.status_message = "Waiting for permissions...".to_string();
    }

    fn update(&mut self, event: Event) -> bool {
        match event {
            Event::PermissionRequestResult(status) => {
                self.permissions_granted = status == PermissionStatus::Granted;
                if self.permissions_granted {
                    // Replay queued toggle from first Alt+g press
                    if self.pending_toggle {
                        self.pending_toggle = false;
                        self.toggle();
                    } else {
                        self.status_message = "Ready. Press Alt+g to toggle.".to_string();
                        self.show_ticks_remaining = FLASH_TICKS;
                        set_timeout(POLL_INTERVAL_SECS);
                    }
                } else {
                    self.status_message = "Permissions denied.".to_string();
                }
                true
            }

            Event::PaneUpdate(manifest) => {
                if self.permissions_granted {
                    self.update_target_pane(&manifest);
                }
                false
            }

            Event::Timer(_elapsed) => {
                self.tick_count += 1;

                // Handle flash visibility countdown
                if self.show_ticks_remaining > 0 {
                    self.show_ticks_remaining -= 1;
                    if self.show_ticks_remaining == 0 && !self.hidden {
                        hide_self();
                        self.hidden = true;
                    }
                }

                if self.permissions_granted {
                    self.on_tick();
                }
                true // re-render to update status
            }

            Event::RunCommandResult(exit_code, stdout, _stderr, context) => {
                if context.get("source").map(|s| s.as_str()) == Some("file_detector") {
                    if exit_code == Some(0) {
                        self.on_file_detector_result(&stdout);
                    }
                }
                false
            }

            _ => false,
        }
    }

    fn pipe(&mut self, pipe_message: PipeMessage) -> bool {
        let is_toggle = pipe_message.name == "toggle"
            || pipe_message
                .payload
                .as_ref()
                .map_or(false, |p| p.contains("toggle"));

        if is_toggle {
            if self.permissions_granted {
                self.toggle();
                return true;
            } else {
                // Queue toggle — will replay after permissions are granted
                self.pending_toggle = true;
            }
        }
        false
    }

    fn render(&mut self, rows: usize, _cols: usize) {
        let state_label = self.state.label();
        let target_info = match &self.target_pane {
            Some(pane_id) => format!("{:?}", pane_id),
            None => "none".to_string(),
        };
        let cwd_info = match &self.target_cwd {
            Some(cwd) => cwd.display().to_string(),
            None => "none".to_string(),
        };

        // Simple status display
        println!("");
        println!("  GSD Autopilot v0.1.0");
        println!("  ━━━━━━━━━━━━━━━━━━━━");
        println!("  State:  {}", state_label);
        println!("  Target: {}", target_info);
        println!("  CWD:    {}", cwd_info);
        if !self.status_message.is_empty() {
            println!("  Status: {}", self.status_message);
        }
        if let Some(ref last) = self.last_command {
            println!("  Last:   {}", last);
        }
        println!("");
        if rows > 10 {
            println!("  Press Alt+g to toggle on/off");
        }
    }
}

// --- Core logic ---

impl GsdAutopilot {
    fn toggle(&mut self) {
        match self.state {
            PluginState::Dormant => {
                if self.target_pane.is_some() {
                    self.state = PluginState::Watching;
                    set_timeout(POLL_INTERVAL_SECS);
                    self.flash_status("⚡ WATCHING — polling every 2s");
                } else {
                    self.flash_status("⚠ No target pane found — focus a terminal first");
                }
            }
            _ => {
                self.state = PluginState::Dormant;
                self.flash_status("⏸ Stopped");
            }
        }
    }

    /// Show the plugin pane briefly with a status message, then auto-hide
    fn flash_status(&mut self, message: &str) {
        self.status_message = message.to_string();
        self.show_ticks_remaining = FLASH_TICKS;
        if self.hidden {
            show_self(true); // show as floating
            self.hidden = false;
        }
        set_timeout(POLL_INTERVAL_SECS);
    }

    fn on_tick(&mut self) {
        match self.state.clone() {
            PluginState::Watching => {
                self.poll_screen_detector();
                self.poll_file_detector();
                set_timeout(POLL_INTERVAL_SECS);
            }
            PluginState::Clearing { command, started_tick } => {
                if self.tick_count - started_tick >= CLEAR_WAIT_TICKS {
                    self.send_command(&command);
                    self.state = PluginState::Sending {
                        command,
                        started_tick: self.tick_count,
                    };
                }
                set_timeout(POLL_INTERVAL_SECS);
            }
            PluginState::Sending { started_tick, .. } => {
                if self.tick_count - started_tick >= SEND_WAIT_TICKS {
                    self.state = PluginState::Watching;
                    self.status_message = "⚡ WATCHING".to_string();
                }
                set_timeout(POLL_INTERVAL_SECS);
            }
            PluginState::Dormant => {}
        }
    }

    fn handle_detected_command(&mut self, command: String, viewport: Option<&[String]>) {
        if let Some(ref last) = self.last_command {
            if *last == command && self.tick_count - self.last_command_tick < DEDUP_TICKS {
                return;
            }
        }

        if let PluginState::Watching = self.state {
            self.log_trigger(&command, viewport);
            self.flash_status(&format!("→ Detected: {} — clearing...", &command));
            self.play_sound("Ping");
            self.send_os_notification("GSD Autopilot", &format!("Detected: {}", &command));
            // Set dedup immediately so re-detection on next tick is blocked
            self.last_command = Some(command.clone());
            self.last_command_tick = self.tick_count;
            self.send_clear();
            self.state = PluginState::Clearing {
                command,
                started_tick: self.tick_count,
            };
        }
    }

    fn log_trigger(&self, command: &str, viewport: Option<&[String]>) {
        let mut content = String::new();
        content.push_str(&format!(
            "=== tick={} state=Watching command={} ===\n",
            self.tick_count, command
        ));
        match viewport {
            Some(lines) => {
                let start = lines.len().saturating_sub(15);
                content.push_str("viewport (last 15 lines):\n");
                for line in &lines[start..] {
                    content.push_str(line);
                    content.push('\n');
                }
            }
            None => {
                content.push_str("source: file_detector (no viewport snapshot)\n");
            }
        }
        content.push_str("---\n");

        let escaped_content = content.replace('\'', "'\\''");
        let script = format!(
            "printf '%s' '{}' >> /tmp/gsd-autopilot.log",
            escaped_content
        );
        let mut context = BTreeMap::new();
        context.insert("source".to_string(), "logger".to_string());
        run_command(&["sh", "-c", &script], context);
    }

    // --- Detectors ---

    fn poll_screen_detector(&mut self) {
        if let Some(pane_id) = self.target_pane {
            match get_pane_scrollback(pane_id, false) {
                Ok(contents) => {
                    if let Some(cmd) = detect_screen_handoff(&contents.viewport) {
                        self.handle_detected_command(cmd, Some(&contents.viewport));
                    }
                }
                Err(_) => {}
            }
        }
    }

    fn poll_file_detector(&self) {
        if let Some(ref cwd) = self.target_cwd {
            let handoff_path = cwd.join(".planning/HANDOFF.json");
            let mut context = BTreeMap::new();
            context.insert("source".to_string(), "file_detector".to_string());
            run_command_with_env_variables_and_cwd(
                &["cat", &handoff_path.to_string_lossy()],
                BTreeMap::new(),
                cwd.clone(),
                context,
            );
        }
    }

    fn on_file_detector_result(&mut self, stdout: &[u8]) {
        if let Some(command) = detect_file_handoff(stdout) {
            self.handle_detected_command(command, None);
        }
    }

    // --- Pane tracking ---

    fn update_target_pane(&mut self, manifest: &PaneManifest) {
        for (_tab_idx, panes) in &manifest.panes {
            for pane in panes {
                if pane.is_focused && !pane.is_plugin {
                    let pane_id = PaneId::Terminal(pane.id);
                    self.target_pane = Some(pane_id);
                    if let Ok(cwd) = get_pane_cwd(pane_id) {
                        self.target_cwd = Some(cwd);
                    }
                    return;
                }
            }
        }

        if self.target_pane.is_some() {
            let target_exists = manifest.panes.values().any(|panes| {
                panes
                    .iter()
                    .any(|p| Some(PaneId::Terminal(p.id)) == self.target_pane)
            });
            if !target_exists {
                self.state = PluginState::Dormant;
                self.target_pane = None;
                self.target_cwd = None;
                self.status_message = "Target pane closed".to_string();
            }
        }
    }

    // --- Actions ---

    fn send_clear(&self) {
        if let Some(pane_id) = self.target_pane {
            write_chars_to_pane_id("/clear\r", pane_id);
        }
    }

    fn send_command(&mut self, command: &str) {
        if let Some(pane_id) = self.target_pane {
            self.flash_status(&format!("→ Sent: {}", command));
            write_chars_to_pane_id(&format!("{}\r", command), pane_id);
            self.play_sound("Glass");
            self.send_os_notification("GSD Autopilot", &format!("Sent: {}", command));
        }
    }

    // --- Audio & OS notifications ---

    fn play_sound(&self, sound_name: &str) {
        let mut context = BTreeMap::new();
        context.insert("source".to_string(), "notification".to_string());

        // macOS: afplay with system sounds
        run_command(
            &[
                "afplay",
                &format!("/System/Library/Sounds/{}.aiff", sound_name),
            ],
            context.clone(),
        );

        // Linux fallback: paplay (PulseAudio) — will silently fail on macOS
        // Uncomment if needed:
        // run_command(
        //     &["paplay", &format!("/usr/share/sounds/freedesktop/stereo/complete.oga")],
        //     context,
        // );
    }

    fn send_os_notification(&self, title: &str, message: &str) {
        let mut context = BTreeMap::new();
        context.insert("source".to_string(), "notification".to_string());

        // macOS notification via osascript
        let script = format!(
            "display notification \"{}\" with title \"{}\"",
            message.replace('"', "\\\""),
            title.replace('"', "\\\""),
        );
        run_command(&["osascript", "-e", &script], context);
    }
}

// --- Detection functions ---

fn is_handoff_marker(line: &str) -> bool {
    // Markers GSD workflows print before a /gsd-* command to signal "do this next":
    //   "Next Up"         — standard handoff
    //   "Next steps"      — bulleted list of upcoming commands
    //   "Run this first"  — prerequisite gate (e.g., UI-SPEC required before planning)
    //
    // Strict match rules:
    //   1. Strip leading decorations (whitespace, bullets, arrows, box chars)
    //   2. The marker must be the START of the remaining content
    //   3. After the marker, only end-of-line or a colon is allowed
    //
    // This rejects prose mentions like "Next steps for debugging..." while
    // still matching "Next Up: /gsd-foo", "Run this first:", and bare headers.
    let stripped = line.trim().trim_start_matches(|c: char| {
        c.is_whitespace()
            || c == '▶'
            || c == '►'
            || c == '•'
            || c == '-'
            || c == '*'
            || c == '│'
    });

    let markers = ["Next Up", "Next steps", "Run this first"];
    for marker in &markers {
        if let Some(after) = stripped.strip_prefix(marker) {
            if after.is_empty() || after.starts_with(':') {
                return true;
            }
        }
    }
    false
}

fn detect_screen_handoff(viewport: &[String]) -> Option<String> {
    let start = viewport.len().saturating_sub(30);
    let search_lines = &viewport[start..];

    // Find the LAST (most recent) handoff marker. Scrollback can contain stale
    // markers from earlier phases; we must always act on the newest one, otherwise
    // the plugin sends an old command and then the new one, queueing them in
    // Claude Code's input buffer.
    let mut marker_idx: Option<usize> = None;
    for (i, line) in search_lines.iter().enumerate() {
        if is_handoff_marker(line) {
            marker_idx = Some(i);
        }
    }

    let idx = marker_idx?;
    // Scan the marker line + a small window after it. GSD workflows print the
    // command on the same line or within a few lines. The 8-line window covers
    // "Run this first:\n\n  /gsd-ui-phase 7" layouts with blank separators,
    // while still stopping before the "Then re-run: ..." secondary command.
    let end = (idx + 8).min(search_lines.len());
    for line in &search_lines[idx..end] {
        if let Some(cmd) = extract_gsd_command(line) {
            if is_autopilot_eligible(&cmd) {
                return Some(cmd);
            }
        }
    }
    None
}

fn is_autopilot_eligible(cmd: &str) -> bool {
    // Only phase-progression commands are safe to auto-run. Informational or
    // meta commands (/gsd-progress, /gsd-help, /gsd-stats, /gsd-intel, ...)
    // often appear first in a "Next Up" bullet list but should NOT be sent by
    // the autopilot — the real workflow step comes after them.
    const ELIGIBLE: &[&str] = &[
        "/gsd-discuss-phase",
        "/gsd-research-phase",
        "/gsd-plan-phase",
        "/gsd-ui-phase",
        "/gsd-execute-phase",
        "/gsd-verify-work",
        "/gsd-secure-phase",
        "/gsd-code-review",
        "/gsd-next",
        "/gsd-complete-milestone",
    ];
    let cmd_part = cmd.split_whitespace().next().unwrap_or(cmd);
    ELIGIBLE.iter().any(|e| cmd_part == *e)
}

fn extract_gsd_command(line: &str) -> Option<String> {
    let pos = line.find("/gsd-")?;
    let rest = line[pos..].trim_start_matches('`');

    // Command token: everything up to whitespace or backtick.
    let cmd_end = rest
        .find(|c: char| c.is_whitespace() || c == '`')
        .unwrap_or(rest.len());
    let command = &rest[..cmd_end];

    // Reject "/gsd-" with no suffix or a non-alphabetic suffix (e.g., "/gsd-.")
    if command.len() <= 5
        || !command
            .as_bytes()
            .get(5)
            .map_or(false, |b| b.is_ascii_alphabetic())
    {
        return None;
    }

    // Optional phase-number argument. GSD uses plain numbers (2) and decimals
    // for inserted phases (72.1). If the next token doesn't start with a digit,
    // return the bare command (e.g., /gsd-next, /gsd-complete-milestone).
    let after_cmd = rest[cmd_end..].trim_start();
    let arg_end = after_cmd
        .find(|c: char| c.is_whitespace() || c == '`')
        .unwrap_or(after_cmd.len());
    let arg = after_cmd[..arg_end].trim_end_matches(|c: char| !c.is_ascii_alphanumeric());

    if !arg.is_empty() && arg.chars().next().map_or(false, |c| c.is_ascii_digit()) {
        Some(format!("{} {}", command, arg))
    } else {
        Some(command.to_string())
    }
}

fn detect_file_handoff(stdout: &[u8]) -> Option<String> {
    let json: serde_json::Value = serde_json::from_slice(stdout).ok()?;
    if json.get("status")?.as_str()? != "paused" {
        return None;
    }
    let next = json.get("next_action")?.as_str()?;
    if next.starts_with("/gsd-") && is_autopilot_eligible(next) {
        Some(next.to_string())
    } else {
        None
    }
}
