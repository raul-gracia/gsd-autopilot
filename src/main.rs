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
    status_message: String,
    show_ticks_remaining: u64, // how many ticks to stay visible
}

register_plugin!(GsdAutopilot);

// --- Constants ---

const POLL_INTERVAL_SECS: f64 = 2.0;
const CLEAR_WAIT_TICKS: u64 = 2;
const SEND_WAIT_TICKS: u64 = 1;
const DEDUP_TICKS: u64 = 30; // ~60s — ignore same command for a full minute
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
                    self.status_message = "Ready. Press Alt+g to toggle.".to_string();
                    // Hide after a brief moment
                    self.show_ticks_remaining = FLASH_TICKS;
                    set_timeout(POLL_INTERVAL_SECS);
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

        if is_toggle && self.permissions_granted {
            self.toggle();
            return true; // render to show updated status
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

    fn handle_detected_command(&mut self, command: String) {
        if let Some(ref last) = self.last_command {
            if *last == command && self.tick_count - self.last_command_tick < DEDUP_TICKS {
                return;
            }
        }

        if let PluginState::Watching = self.state {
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

    // --- Detectors ---

    fn poll_screen_detector(&mut self) {
        if let Some(pane_id) = self.target_pane {
            match get_pane_scrollback(pane_id, false) {
                Ok(contents) => {
                    if let Some(cmd) = detect_screen_handoff(&contents.viewport) {
                        self.handle_detected_command(cmd);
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
            self.handle_detected_command(command);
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

fn detect_screen_handoff(viewport: &[String]) -> Option<String> {
    let start = viewport.len().saturating_sub(30);
    let search_lines = &viewport[start..];
    let mut found_next_up = false;

    for line in search_lines {
        if line.contains("Next Up") || line.contains("▶") {
            found_next_up = true;
        }
        if found_next_up {
            if let Some(cmd) = extract_gsd_command(line) {
                return Some(cmd);
            }
        }
    }
    None
}

fn extract_gsd_command(line: &str) -> Option<String> {
    let commands = [
        "/gsd-execute-phase",
        "/gsd-plan-phase",
        "/gsd-discuss-phase",
        "/gsd-research-phase",
        "/gsd-verify-work",
        "/gsd-complete-milestone",
        "/gsd-next",
    ];

    for prefix in &commands {
        if let Some(pos) = line.find(prefix) {
            let rest = &line[pos..];
            let cmd = rest
                .trim_start_matches('`')
                .trim_end_matches('`')
                .trim();
            let parts: Vec<&str> = cmd.splitn(3, ' ').collect();
            return match parts.len() {
                1 => Some(parts[0].to_string()),
                _ => Some(format!("{} {}", parts[0], parts[1])),
            };
        }
    }
    None
}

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
