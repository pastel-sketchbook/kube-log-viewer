//! Pure TUI workspace state machine (`WorkspaceSession`).
//!
//! This module contains **zero** I/O, **zero** `tokio::spawn`, and **zero**
//! Kubernetes transport imports. Every user action ([`Self::apply_key`]) and
//! incoming background event ([`Self::apply_event`]) mutates in-memory state
//! and returns a `Vec<Effect>` describing any side effects for
//! [`crate::runtime::TuiRuntime`] to execute.

use std::time::Duration;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use jiff::{SignedDuration, Timestamp, ZonedDateTime};
use ratatui::widgets::ListState;
use tracing::{debug, error, info};

use kube_log_core::classify::is_health_check_line;
use kube_log_core::cluster::PodInfo;
use kube_log_core::parse::{TIMESTAMP_RE, parse_log_timestamp, strip_ansi_escape_sequences};

use crate::auth_policy;
use crate::event::AppEvent;
use crate::log_export::{EXPORT_FORMAT_OPTIONS, ExportFormat, ExportMetadata, ExportRequest};
use crate::prefs::Prefs;
use crate::theme::{THEMES, Theme, theme_index_by_name, theme_name_at};

// ---------------------------------------------------------------------------
// Workspace UI enums & value types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Pods,
    Logs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PopupKind {
    Namespaces,
    Contexts,
    Containers,
    TimeRange,
    ExportFormat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputMode {
    Normal,
    Search,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TimestampMode {
    Utc,
    #[default]
    Local,
    Relative,
}

impl TimestampMode {
    pub fn cycle(self) -> Self {
        match self {
            Self::Utc => Self::Local,
            Self::Local => Self::Relative,
            Self::Relative => Self::Utc,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Utc => "UTC",
            Self::Local => "Local",
            Self::Relative => "Relative",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TimeRange {
    #[default]
    All,
    Last(Duration),
}

/// Predefined time range options shown in the popup.
pub const TIME_RANGE_OPTIONS: &[(&str, TimeRange)] = &[
    ("All", TimeRange::All),
    ("Last 5m", TimeRange::Last(Duration::from_secs(5 * 60))),
    ("Last 15m", TimeRange::Last(Duration::from_secs(15 * 60))),
    ("Last 30m", TimeRange::Last(Duration::from_secs(30 * 60))),
    ("Last 1h", TimeRange::Last(Duration::from_secs(60 * 60))),
    ("Last 6h", TimeRange::Last(Duration::from_secs(6 * 60 * 60))),
    (
        "Last 24h",
        TimeRange::Last(Duration::from_secs(24 * 60 * 60)),
    ),
];

impl TimeRange {
    pub fn label(self) -> &'static str {
        for &(name, range) in TIME_RANGE_OPTIONS {
            if range == self {
                return name;
            }
        }
        "Custom"
    }
}

// ---------------------------------------------------------------------------
// Multi-stream state
// ---------------------------------------------------------------------------

/// Maximum number of concurrent log streams.
pub const MAX_STREAMS: usize = 4;

/// A log line tagged with the source pod name and pre-parsed filter metadata.
/// Empty `source` indicates a system/internal message (errors, info).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaggedLine {
    pub source: String,
    pub line: String,
    pub timestamp: Option<Timestamp>,
    pub is_health_check: bool,
}

impl TaggedLine {
    /// Parse a raw container log line once at ingest (ANSI stripping, leading
    /// timestamp extraction, and health-check classification).
    pub fn from_raw(source: String, raw: &str) -> Self {
        let line = strip_ansi_escape_sequences(raw).into_owned();
        let timestamp = TIMESTAMP_RE
            .find(&line)
            .and_then(|m| parse_log_timestamp(&line[..m.end()]));
        let is_health_check = is_health_check_line(&line);
        Self {
            source,
            line,
            timestamp,
            is_health_check,
        }
    }

    pub fn system(line: String) -> Self {
        Self {
            source: String::new(),
            line,
            timestamp: None,
            is_health_check: false,
        }
    }
}

/// How multiple log streams are displayed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StreamMode {
    /// One stream, classic single-pod view.
    #[default]
    Single,
    /// All streams interleaved chronologically, pod tag prefix per line.
    Merged,
    /// Stacked horizontal panes (top to bottom), one per stream (up to 4).
    Split,
}

/// Per-pane TUI view state for a log stream in split mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogViewState {
    pub scroll_offset: usize,
    pub follow_mode: bool,
}

impl Default for LogViewState {
    fn default() -> Self {
        Self {
            scroll_offset: 0,
            follow_mode: true,
        }
    }
}

/// Pure view/identity entry for an active log stream (runtime cancellation
/// handles live in [`crate::runtime::TuiRuntime`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamEntry {
    pub pod_name: String,
    pub container: Option<String>,
    pub view: LogViewState,
}

// ---------------------------------------------------------------------------
// Side-effect contract
// ---------------------------------------------------------------------------

/// Side effects requested by [`WorkspaceSession`] transitions and executed by
/// [`crate::runtime::TuiRuntime`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    LoadContexts,
    LoadNamespaces {
        context: String,
    },
    WatchPods {
        context: String,
        namespace: String,
    },
    StartLogStream {
        context: String,
        namespace: String,
        pod_name: String,
        container: Option<String>,
    },
    CancelLogStream {
        pod_name: String,
    },
    CancelAllStreams,
    ExportLogs(ExportRequest),
    StartAzureLogin,
    /// Invalidate cached K8s clients to completion before reloading contexts.
    ReloadClusterAfterAuth,
    SavePrefs(Prefs),
}

// ---------------------------------------------------------------------------
// WorkspaceSession
// ---------------------------------------------------------------------------

/// Pure interactive TUI workspace state machine.
pub struct WorkspaceSession {
    // K8s state
    pub contexts: Vec<String>,
    pub current_context: String,
    pub namespaces: Vec<String>,
    pub current_namespace: String,
    pub pods: Vec<PodInfo>,

    /// Saved context from prefs, consumed on first `ContextsLoaded`.
    saved_context: Option<String>,
    /// Saved namespace from prefs, consumed on first `NamespacesLoaded`.
    saved_namespace: Option<String>,

    // UI state
    pub focus: Focus,
    pub pod_list_state: ListState,
    pub log_scroll_offset: usize,
    pub follow_mode: bool,
    pub wrap_lines: bool,
    pub wide_logs: bool,
    pub json_mode: bool,
    pub timestamp_mode: TimestampMode,
    pub time_range: TimeRange,
    pub hide_health_checks: bool,
    pub input_mode: InputMode,
    pub search_query: String,
    pub show_help: bool,

    // Popup state
    pub popup: Option<PopupKind>,
    pub popup_list_state: ListState,

    // Log state
    pub log_lines: Vec<TaggedLine>,
    pub selected_pod: Option<String>,
    pub selected_container: Option<String>,
    pub containers: Vec<String>,

    // Multi-stream state
    pub streams: Vec<StreamEntry>,
    pub stream_mode: StreamMode,
    pub active_pane: usize,

    // Theme
    pub theme_index: usize,

    // Auth state
    pub az_login_in_progress: bool,

    // Terminal dimensions (updated on Resize events)
    pub last_terminal_height: u16,

    // Control
    pub should_quit: bool,
}

impl WorkspaceSession {
    /// Construct a new session seeded from user [`Prefs`].
    pub fn with_prefs(prefs: Prefs) -> Self {
        Self {
            contexts: Vec::new(),
            current_context: String::new(),
            namespaces: Vec::new(),
            current_namespace: prefs
                .namespace
                .clone()
                .unwrap_or_else(|| String::from("default")),
            pods: Vec::new(),

            saved_context: prefs.context.clone(),
            saved_namespace: prefs.namespace.clone(),

            focus: Focus::Pods,
            pod_list_state: ListState::default(),
            log_scroll_offset: 0,
            follow_mode: true,
            wrap_lines: false,
            wide_logs: false,
            json_mode: true,
            timestamp_mode: TimestampMode::default(),
            time_range: TimeRange::default(),
            hide_health_checks: true,
            input_mode: InputMode::Normal,
            search_query: String::new(),
            show_help: false,

            popup: None,
            popup_list_state: ListState::default(),

            log_lines: Vec::new(),
            selected_pod: None,
            selected_container: None,
            containers: Vec::new(),

            streams: Vec::new(),
            stream_mode: StreamMode::default(),
            active_pane: 0,

            theme_index: theme_index_by_name(prefs.theme.as_deref()),

            az_login_in_progress: false,
            last_terminal_height: 24,
            should_quit: false,
        }
    }

    // -- Key transitions ----------------------------------------------------

    /// Apply a keyboard event and return any resulting side effects.
    pub fn apply_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.should_quit = true;
            return Vec::new();
        }

        match (self.popup.is_some(), self.input_mode) {
            (true, _) => self.apply_popup_key(key),
            (_, InputMode::Search) => {
                self.apply_search_key(key);
                Vec::new()
            }
            _ => self.apply_normal_key(key),
        }
    }

    fn apply_normal_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        let mut effects = Vec::new();
        match key.code {
            KeyCode::Char('q') => self.should_quit = true,
            KeyCode::Char('?') => self.show_help = !self.show_help,
            KeyCode::Char('n') => self.open_popup(PopupKind::Namespaces),
            KeyCode::Char('c') => self.open_popup(PopupKind::Contexts),
            KeyCode::Char('s') if !self.containers.is_empty() => {
                self.open_popup(PopupKind::Containers);
            }
            KeyCode::Char('/') => {
                self.input_mode = InputMode::Search;
                self.search_query.clear();
            }
            KeyCode::Char('f') => {
                if self.stream_mode == StreamMode::Split {
                    if let Some(entry) = self.streams.get_mut(self.active_pane) {
                        entry.view.follow_mode = !entry.view.follow_mode;
                    }
                } else {
                    self.follow_mode = !self.follow_mode;
                }
            }
            KeyCode::Char('w') => self.wide_logs = !self.wide_logs,
            KeyCode::Char('W') => self.wrap_lines = !self.wrap_lines,
            KeyCode::Char('J') => self.json_mode = !self.json_mode,
            KeyCode::Char('H') => self.hide_health_checks = !self.hide_health_checks,
            KeyCode::Char('T') => self.timestamp_mode = self.timestamp_mode.cycle(),
            KeyCode::Char('R') => self.open_popup(PopupKind::TimeRange),
            KeyCode::Char('t') => {
                effects.push(self.cycle_theme());
            }
            KeyCode::Char('E') => {
                if self.json_mode {
                    self.open_popup(PopupKind::ExportFormat);
                } else if let Some(effect) = self.request_export(ExportFormat::PlainText) {
                    effects.push(effect);
                }
            }
            KeyCode::Tab => {
                self.focus = match self.focus {
                    Focus::Pods => Focus::Logs,
                    Focus::Logs => Focus::Pods,
                };
            }
            KeyCode::Esc => {
                if self.show_help {
                    self.show_help = false;
                } else if !self.search_query.is_empty() {
                    self.search_query.clear();
                }
            }
            KeyCode::Up | KeyCode::Char('k') => self.navigate_up(),
            KeyCode::Down | KeyCode::Char('j') => self.navigate_down(),
            KeyCode::Enter => effects.extend(self.select_current_pod()),
            KeyCode::Char('G') => self.scroll_to_bottom(),
            KeyCode::Char('g') => self.scroll_to_top(),
            KeyCode::PageUp => self.page_up(),
            KeyCode::PageDown => self.page_down(),
            // Multi-stream keybindings
            KeyCode::Char('M') => {
                if let Some(effect) = self.add_stream() {
                    effects.push(effect);
                }
            }
            KeyCode::Char('V') => self.cycle_view(),
            KeyCode::Char('X') => {
                if let Some(effect) = self.remove_last_stream() {
                    effects.push(effect);
                }
            }
            KeyCode::Char('1') if self.stream_mode == StreamMode::Split => {
                self.active_pane = 0;
            }
            KeyCode::Char('2')
                if self.stream_mode == StreamMode::Split && self.streams.len() >= 2 =>
            {
                self.active_pane = 1;
            }
            KeyCode::Char('3')
                if self.stream_mode == StreamMode::Split && self.streams.len() >= 3 =>
            {
                self.active_pane = 2;
            }
            KeyCode::Char('4')
                if self.stream_mode == StreamMode::Split && self.streams.len() >= 4 =>
            {
                self.active_pane = 3;
            }
            _ => {}
        }
        effects
    }

    fn apply_popup_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.popup = None;
                Vec::new()
            }
            KeyCode::Up | KeyCode::Char('k') => {
                let i = self.popup_list_state.selected().unwrap_or(0);
                if i > 0 {
                    self.popup_list_state.select(Some(i - 1));
                }
                Vec::new()
            }
            KeyCode::Down | KeyCode::Char('j') => {
                let len = self.popup_items_len();
                let i = self.popup_list_state.selected().unwrap_or(0);
                if i + 1 < len {
                    self.popup_list_state.select(Some(i + 1));
                }
                Vec::new()
            }
            KeyCode::Enter => self.confirm_picker(),
            _ => Vec::new(),
        }
    }

    fn apply_search_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc | KeyCode::Enter => self.input_mode = InputMode::Normal,
            KeyCode::Backspace => {
                self.search_query.pop();
            }
            KeyCode::Char(c) => self.search_query.push(c),
            _ => {}
        }
    }

    // -- Navigation ---------------------------------------------------------

    fn navigate_up(&mut self) {
        match (self.focus, self.stream_mode) {
            (Focus::Pods, _) => {
                let i = self.pod_list_state.selected().unwrap_or(0);
                if i > 0 {
                    self.pod_list_state.select(Some(i - 1));
                }
            }
            (Focus::Logs, StreamMode::Split) => {
                if let Some(entry) = self.streams.get_mut(self.active_pane) {
                    entry.view.follow_mode = false;
                    entry.view.scroll_offset = entry.view.scroll_offset.saturating_sub(1);
                }
            }
            (Focus::Logs, _) => {
                self.follow_mode = false;
                self.log_scroll_offset = self.log_scroll_offset.saturating_sub(1);
            }
        }
    }

    fn navigate_down(&mut self) {
        match (self.focus, self.stream_mode) {
            (Focus::Pods, _) => {
                let len = self.pods.len();
                let i = self.pod_list_state.selected().unwrap_or(0);
                if len > 0 && i + 1 < len {
                    self.pod_list_state.select(Some(i + 1));
                }
            }
            (Focus::Logs, StreamMode::Split) => {
                let max = self
                    .filtered_log_lines_for_pane(self.active_pane)
                    .len()
                    .saturating_sub(1);
                if let Some(entry) = self.streams.get_mut(self.active_pane) {
                    entry.view.follow_mode = false;
                    if entry.view.scroll_offset < max {
                        entry.view.scroll_offset += 1;
                    }
                }
            }
            (Focus::Logs, _) => {
                self.follow_mode = false;
                let max = self.filtered_log_lines().len().saturating_sub(1);
                if self.log_scroll_offset < max {
                    self.log_scroll_offset += 1;
                }
            }
        }
    }

    fn scroll_to_bottom(&mut self) {
        match (self.focus, self.stream_mode) {
            (Focus::Pods, _) => {}
            (Focus::Logs, StreamMode::Split) => {
                let max = self
                    .filtered_log_lines_for_pane(self.active_pane)
                    .len()
                    .saturating_sub(1);
                if let Some(entry) = self.streams.get_mut(self.active_pane) {
                    entry.view.follow_mode = true;
                    entry.view.scroll_offset = max;
                }
            }
            (Focus::Logs, _) => {
                self.follow_mode = true;
                self.log_scroll_offset = self.filtered_log_lines().len().saturating_sub(1);
            }
        }
    }

    fn scroll_to_top(&mut self) {
        match (self.focus, self.stream_mode) {
            (Focus::Pods, _) => {}
            (Focus::Logs, StreamMode::Split) => {
                if let Some(entry) = self.streams.get_mut(self.active_pane) {
                    entry.view.follow_mode = false;
                    entry.view.scroll_offset = 0;
                }
            }
            (Focus::Logs, _) => {
                self.follow_mode = false;
                self.log_scroll_offset = 0;
            }
        }
    }

    fn page_size(&self) -> usize {
        (self.last_terminal_height as usize / 2).max(1)
    }

    fn page_up(&mut self) {
        let page = self.page_size();
        match (self.focus, self.stream_mode) {
            (Focus::Pods, _) => {}
            (Focus::Logs, StreamMode::Split) => {
                if let Some(entry) = self.streams.get_mut(self.active_pane) {
                    entry.view.follow_mode = false;
                    entry.view.scroll_offset = entry.view.scroll_offset.saturating_sub(page);
                }
            }
            (Focus::Logs, _) => {
                self.follow_mode = false;
                self.log_scroll_offset = self.log_scroll_offset.saturating_sub(page);
            }
        }
    }

    fn page_down(&mut self) {
        let page = self.page_size();
        match (self.focus, self.stream_mode) {
            (Focus::Pods, _) => {}
            (Focus::Logs, StreamMode::Split) => {
                let max = self
                    .filtered_log_lines_for_pane(self.active_pane)
                    .len()
                    .saturating_sub(1);
                if let Some(entry) = self.streams.get_mut(self.active_pane) {
                    entry.view.scroll_offset = (entry.view.scroll_offset + page).min(max);
                }
            }
            (Focus::Logs, _) => {
                let max = self.filtered_log_lines().len().saturating_sub(1);
                self.log_scroll_offset = (self.log_scroll_offset + page).min(max);
            }
        }
    }

    // -- Pod selection & streaming ------------------------------------------

    fn select_current_pod(&mut self) -> Vec<Effect> {
        if self.focus != Focus::Pods {
            return Vec::new();
        }
        let Some(i) = self.pod_list_state.selected() else {
            return Vec::new();
        };
        let Some(pod) = self.pods.get(i) else {
            return Vec::new();
        };

        let pod_name = pod.name.clone();
        self.selected_pod = Some(pod_name.clone());
        self.containers = pod.containers.clone();
        self.log_lines.clear();
        self.log_scroll_offset = 0;
        self.follow_mode = true;
        self.stream_mode = StreamMode::Single;
        self.active_pane = 0;

        let container = self.containers.first().cloned();
        self.selected_container = container.clone();

        self.replace_streams_with(&pod_name, container)
    }

    fn replace_streams_with(&mut self, pod_name: &str, container: Option<String>) -> Vec<Effect> {
        info!(pod = pod_name, container = ?container, "starting log stream");
        self.streams.clear();
        self.streams.push(StreamEntry {
            pod_name: pod_name.to_string(),
            container: container.clone(),
            view: LogViewState::default(),
        });

        vec![
            Effect::CancelAllStreams,
            Effect::StartLogStream {
                context: self.current_context.clone(),
                namespace: self.current_namespace.clone(),
                pod_name: pod_name.to_string(),
                container,
            },
        ]
    }

    fn add_stream(&mut self) -> Option<Effect> {
        if self.focus != Focus::Pods {
            return None;
        }
        let i = self.pod_list_state.selected()?;
        let pod = self.pods.get(i)?;

        if self.streams.len() >= MAX_STREAMS {
            self.log_lines.push(TaggedLine::system(format!(
                "[INFO] Maximum {MAX_STREAMS} concurrent streams reached"
            )));
            return None;
        }

        let pod_name = pod.name.clone();
        if self.streams.iter().any(|h| h.pod_name == pod_name) {
            return None;
        }

        let container = pod.containers.first().cloned();
        info!(pod = %pod_name, "adding stream");
        self.streams.push(StreamEntry {
            pod_name: pod_name.clone(),
            container: container.clone(),
            view: LogViewState::default(),
        });
        self.stream_mode = StreamMode::Merged;

        Some(Effect::StartLogStream {
            context: self.current_context.clone(),
            namespace: self.current_namespace.clone(),
            pod_name,
            container,
        })
    }

    fn cycle_view(&mut self) {
        if self.streams.len() < 2 {
            return;
        }
        self.stream_mode = match self.stream_mode {
            StreamMode::Single => StreamMode::Merged,
            StreamMode::Merged => StreamMode::Split,
            StreamMode::Split => StreamMode::Single,
        };
        if self.active_pane >= self.streams.len() {
            self.active_pane = 0;
        }
    }

    fn remove_last_stream(&mut self) -> Option<Effect> {
        if self.streams.len() <= 1 {
            return None;
        }
        let removed = self.streams.pop()?;
        debug!(pod = %removed.pod_name, "removing stream");
        if self.streams.len() <= 1 {
            self.stream_mode = StreamMode::Single;
            self.active_pane = 0;
        }
        if self.active_pane >= self.streams.len() {
            self.active_pane = self.streams.len().saturating_sub(1);
        }
        Some(Effect::CancelLogStream {
            pod_name: removed.pod_name,
        })
    }

    // -- Popups -------------------------------------------------------------

    fn open_popup(&mut self, kind: PopupKind) {
        self.popup_list_state = ListState::default();

        let selected = match kind {
            PopupKind::Namespaces => self
                .namespaces
                .iter()
                .position(|n| n == &self.current_namespace),
            PopupKind::Contexts => self
                .contexts
                .iter()
                .position(|c| c == &self.current_context),
            PopupKind::Containers => self
                .selected_container
                .as_ref()
                .and_then(|sc| self.containers.iter().position(|c| c == sc)),
            PopupKind::TimeRange => TIME_RANGE_OPTIONS
                .iter()
                .position(|&(_, r)| r == self.time_range),
            PopupKind::ExportFormat => Some(0),
        };

        self.popup_list_state.select(selected.or(Some(0)));
        self.popup = Some(kind);
    }

    fn popup_items_len(&self) -> usize {
        match self.popup {
            Some(PopupKind::Namespaces) => self.namespaces.len(),
            Some(PopupKind::Contexts) => self.contexts.len(),
            Some(PopupKind::Containers) => self.containers.len(),
            Some(PopupKind::TimeRange) => TIME_RANGE_OPTIONS.len(),
            Some(PopupKind::ExportFormat) => EXPORT_FORMAT_OPTIONS.len(),
            None => 0,
        }
    }

    fn confirm_picker(&mut self) -> Vec<Effect> {
        let Some(kind) = self.popup else {
            return Vec::new();
        };
        let Some(i) = self.popup_list_state.selected() else {
            return Vec::new();
        };

        let mut effects = Vec::new();
        match kind {
            PopupKind::Namespaces => {
                if let Some(ns) = self.namespaces.get(i).cloned() {
                    info!(namespace = %ns, "switching namespace");
                    self.current_namespace = ns.clone();
                    self.selected_pod = None;
                    self.selected_container = None;
                    self.log_lines.clear();
                    self.containers.clear();
                    self.streams.clear();
                    self.stream_mode = StreamMode::Single;
                    self.active_pane = 0;

                    effects.push(Effect::CancelAllStreams);
                    effects.push(Effect::WatchPods {
                        context: self.current_context.clone(),
                        namespace: ns,
                    });
                    effects.push(Effect::SavePrefs(self.prefs_snapshot()));
                }
            }
            PopupKind::Contexts => {
                if let Some(ctx) = self.contexts.get(i).cloned() {
                    info!(context = %ctx, "switching context");
                    self.current_context = ctx.clone();
                    self.current_namespace = String::from("default");
                    self.selected_pod = None;
                    self.selected_container = None;
                    self.log_lines.clear();
                    self.pods.clear();
                    self.namespaces.clear();
                    self.containers.clear();
                    self.streams.clear();
                    self.stream_mode = StreamMode::Single;
                    self.active_pane = 0;

                    effects.push(Effect::CancelAllStreams);
                    effects.push(Effect::LoadNamespaces {
                        context: ctx.clone(),
                    });
                    effects.push(Effect::WatchPods {
                        context: ctx,
                        namespace: self.current_namespace.clone(),
                    });
                    effects.push(Effect::SavePrefs(self.prefs_snapshot()));
                }
            }
            PopupKind::Containers => {
                if let Some(container) = self.containers.get(i).cloned() {
                    info!(container = %container, "switching container");
                    self.selected_container = Some(container.clone());
                    self.log_lines.clear();
                    self.log_scroll_offset = 0;
                    self.follow_mode = true;
                    self.stream_mode = StreamMode::Single;
                    self.active_pane = 0;

                    if let Some(pod) = self.selected_pod.clone() {
                        effects.extend(self.replace_streams_with(&pod, Some(container)));
                    }
                }
            }
            PopupKind::TimeRange => {
                if let Some(&(label, range)) = TIME_RANGE_OPTIONS.get(i) {
                    info!(range = label, "setting time range filter");
                    self.time_range = range;
                }
            }
            PopupKind::ExportFormat => {
                if let Some(&(_, format)) = EXPORT_FORMAT_OPTIONS.get(i)
                    && let Some(effect) = self.request_export(format)
                {
                    effects.push(effect);
                }
            }
        }

        self.popup = None;
        effects
    }

    // -- Cluster / background event transitions -----------------------------

    /// Apply an incoming background [`AppEvent`] and return any follow-up effects.
    pub fn apply_event(&mut self, event: AppEvent) -> Vec<Effect> {
        let mut effects = Vec::new();
        match event {
            AppEvent::ContextsLoaded(contexts, current) => {
                let chosen = self
                    .saved_context
                    .take()
                    .filter(|c| contexts.contains(c))
                    .unwrap_or(current);
                info!(count = contexts.len(), current = %chosen, "contexts loaded");
                self.contexts = contexts;
                self.current_context = chosen.clone();
                effects.push(Effect::LoadNamespaces {
                    context: chosen.clone(),
                });
                effects.push(Effect::WatchPods {
                    context: chosen,
                    namespace: self.current_namespace.clone(),
                });
            }
            AppEvent::NamespacesLoaded(context, namespaces) => {
                if context != self.current_context {
                    debug!(
                        stale_context = %context,
                        current_context = %self.current_context,
                        "discarding stale namespace list"
                    );
                } else {
                    debug!(count = namespaces.len(), "namespaces loaded");
                    let prev_namespace = self.current_namespace.clone();
                    self.namespaces = namespaces;

                    if let Some(saved) = self.saved_namespace.take()
                        && self.namespaces.contains(&saved)
                    {
                        self.current_namespace = saved;
                    }

                    if !self.namespaces.contains(&self.current_namespace) {
                        self.current_namespace = self
                            .namespaces
                            .first()
                            .cloned()
                            .unwrap_or_else(|| "default".to_string());
                    }

                    if self.current_namespace != prev_namespace {
                        effects.push(Effect::WatchPods {
                            context: self.current_context.clone(),
                            namespace: self.current_namespace.clone(),
                        });
                    }
                }
            }
            AppEvent::PodsUpdated(pods) => {
                debug!(count = pods.len(), "pods updated");

                let prev_name = self
                    .pod_list_state
                    .selected()
                    .and_then(|i| self.pods.get(i))
                    .map(|p| p.name.clone());

                self.pods = pods;

                let new_index =
                    prev_name.and_then(|name| self.pods.iter().position(|p| p.name == name));

                match new_index {
                    Some(i) => self.pod_list_state.select(Some(i)),
                    None if !self.pods.is_empty() => self.pod_list_state.select(Some(0)),
                    None => self.pod_list_state.select(None),
                }
            }
            AppEvent::LogLine(source, line) => {
                self.log_lines.push(TaggedLine::from_raw(source, &line));
                if self.log_lines.len() > 50_000 {
                    debug!("log line cap reached, draining oldest 10,000 lines");
                    self.log_lines.drain(..10_000);
                }
            }
            AppEvent::LogStreamEnded(source) => {
                debug!(pod = %source, "log stream ended");
                if let Some(pos) = self.streams.iter().position(|h| h.pod_name == source) {
                    self.streams.remove(pos);
                    if self.streams.len() <= 1 {
                        self.stream_mode = StreamMode::Single;
                        self.active_pane = 0;
                    } else if self.active_pane >= self.streams.len() {
                        self.active_pane = self.streams.len().saturating_sub(1);
                    }
                }
            }
            AppEvent::AzLoginCompleted(result) => {
                self.az_login_in_progress = false;
                match result {
                    Ok(()) => {
                        self.log_lines.push(TaggedLine::system(
                            "[INFO] az login succeeded — reloading cluster data…".to_string(),
                        ));
                        effects.push(Effect::ReloadClusterAfterAuth);
                    }
                    Err(msg) => {
                        error!(message = %msg, "az login failed");
                        self.log_lines.push(TaggedLine::system(format!(
                            "[ERROR] az login failed: {msg}"
                        )));
                    }
                }
            }
            AppEvent::ExportCompleted(path) => {
                info!(path = %path, "export completed");
                self.log_lines
                    .push(TaggedLine::system(format!("[INFO] Exported to {path}")));
            }
            AppEvent::Error(msg) => {
                error!(message = %msg, "background task error");
                if auth_policy::is_auth_error(&msg) {
                    self.log_lines.push(TaggedLine::system(format!(
                        "[ERROR] {msg} (Azure credentials expired — run `az login`)"
                    )));
                    if !self.az_login_in_progress {
                        self.az_login_in_progress = true;
                        self.log_lines.push(TaggedLine::system(
                            "[INFO] Azure credentials expired — opening browser for login…"
                                .to_string(),
                        ));
                        effects.push(Effect::StartAzureLogin);
                    }
                } else {
                    self.log_lines
                        .push(TaggedLine::system(format!("[ERROR] {msg}")));
                }
            }
        }
        effects
    }

    // -- Theme & prefs ------------------------------------------------------

    pub fn theme(&self) -> &Theme {
        &THEMES[self.theme_index]
    }

    pub fn cycle_theme(&mut self) -> Effect {
        self.theme_index = (self.theme_index + 1) % THEMES.len();
        Effect::SavePrefs(self.prefs_snapshot())
    }

    pub fn prefs_snapshot(&self) -> Prefs {
        Prefs {
            theme: theme_name_at(self.theme_index).map(str::to_owned),
            context: Some(self.current_context.clone()).filter(|s| !s.is_empty()),
            namespace: Some(self.current_namespace.clone()).filter(|s| !s.is_empty()),
        }
    }

    // -- Log querying & export requests -------------------------------------

    pub fn filtered_log_lines(&self) -> Vec<&TaggedLine> {
        self.filtered_log_lines_at(Timestamp::now())
    }

    /// Filter log lines deterministically against an explicit wall-clock `now`.
    ///
    /// Uses pre-parsed `is_health_check` and `timestamp` fields populated at
    /// ingest so render frames do not re-run regexes across the log buffer.
    pub fn filtered_log_lines_at(&self, now: Timestamp) -> Vec<&TaggedLine> {
        let search_lower = if self.search_query.is_empty() {
            None
        } else {
            Some(self.search_query.to_lowercase())
        };

        let cutoff = match self.time_range {
            TimeRange::All => None,
            TimeRange::Last(dur) => {
                Some(now - SignedDuration::try_from(dur).unwrap_or(SignedDuration::ZERO))
            }
        };

        let mut lines: Vec<&TaggedLine> = self
            .log_lines
            .iter()
            .filter(|tl| {
                if self.hide_health_checks && tl.is_health_check {
                    return false;
                }
                if let Some(ref lower) = search_lower
                    && !tl.line.to_lowercase().contains(lower)
                {
                    return false;
                }
                if let (Some(cutoff_dt), Some(dt)) = (cutoff, tl.timestamp) {
                    return dt >= cutoff_dt;
                }
                true
            })
            .collect();

        if self.stream_mode == StreamMode::Merged && self.streams.len() > 1 {
            lines.sort_by_key(|tl| tl.timestamp.unwrap_or(Timestamp::MAX));
        }

        lines
    }

    pub fn filtered_log_lines_for_pane(&self, pane_idx: usize) -> Vec<&TaggedLine> {
        self.filtered_log_lines_for_pane_at(pane_idx, Timestamp::now())
    }

    pub fn filtered_log_lines_for_pane_at(
        &self,
        pane_idx: usize,
        now: Timestamp,
    ) -> Vec<&TaggedLine> {
        let source = self
            .streams
            .get(pane_idx)
            .map(|h| h.pod_name.as_str())
            .unwrap_or("");

        self.filtered_log_lines_at(now)
            .into_iter()
            .filter(|tl| tl.source.is_empty() || tl.source == source)
            .collect()
    }

    fn collect_export_lines(&self, now: Timestamp) -> Vec<(String, String)> {
        let lines = if self.stream_mode == StreamMode::Split {
            self.filtered_log_lines_for_pane_at(self.active_pane, now)
        } else {
            self.filtered_log_lines_at(now)
        };
        lines
            .into_iter()
            .map(|tl| (tl.source.clone(), tl.line.clone()))
            .collect()
    }

    fn export_metadata_at(&self, exported_at: ZonedDateTime) -> ExportMetadata {
        let pod_names: Vec<String> = if self.stream_mode == StreamMode::Split {
            self.streams
                .get(self.active_pane)
                .map(|h| vec![h.pod_name.clone()])
                .unwrap_or_default()
        } else {
            self.streams.iter().map(|h| h.pod_name.clone()).collect()
        };
        ExportMetadata {
            context: self.current_context.clone(),
            namespace: self.current_namespace.clone(),
            pod_names,
            exported_at,
        }
    }

    fn request_export(&mut self, format: ExportFormat) -> Option<Effect> {
        self.request_export_at(format, ZonedDateTime::now())
    }

    pub fn request_export_at(
        &mut self,
        format: ExportFormat,
        now: ZonedDateTime,
    ) -> Option<Effect> {
        let lines = self.collect_export_lines(now.timestamp());
        if lines.is_empty() {
            self.log_lines.push(TaggedLine::system(
                "[INFO] Nothing to export — no log lines".to_string(),
            ));
            return None;
        }
        Some(Effect::ExportLogs(ExportRequest {
            format,
            meta: self.export_metadata_at(now),
            lines,
            include_source_prefix: self.stream_mode == StreamMode::Merged,
        }))
    }
}

// ---------------------------------------------------------------------------
// Synchronous, hermetic unit & contract tests (zero I/O, zero tokio)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl_key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::CONTROL)
    }

    fn tl(line: &str) -> TaggedLine {
        TaggedLine::from_raw(String::new(), line)
    }

    fn tl_src(source: &str, line: &str) -> TaggedLine {
        TaggedLine::from_raw(source.to_string(), line)
    }

    fn session() -> WorkspaceSession {
        WorkspaceSession::with_prefs(Prefs::default())
    }

    fn session_with_pods() -> WorkspaceSession {
        let mut s = session();
        s.current_context = "aks-dev".into();
        s.current_namespace = "default".into();
        s.pods = vec![
            PodInfo {
                name: "pod-a".into(),
                status: "Running".into(),
                ready: "1/1".into(),
                restarts: 0,
                containers: vec!["main".into()],
            },
            PodInfo {
                name: "pod-b".into(),
                status: "Running".into(),
                ready: "2/2".into(),
                restarts: 1,
                containers: vec!["web".into(), "sidecar".into()],
            },
        ];
        s.pod_list_state.select(Some(0));
        s
    }

    fn stream_entry(name: &str) -> StreamEntry {
        StreamEntry {
            pod_name: name.to_string(),
            container: Some("main".to_string()),
            view: LogViewState::default(),
        }
    }

    #[test]
    fn quit_and_help_and_focus_toggles() {
        let mut s = session();
        s.apply_key(key(KeyCode::Char('?')));
        assert!(s.show_help);
        s.apply_key(key(KeyCode::Esc));
        assert!(!s.show_help);

        assert_eq!(s.focus, Focus::Pods);
        s.apply_key(key(KeyCode::Tab));
        assert_eq!(s.focus, Focus::Logs);
        s.apply_key(key(KeyCode::Tab));
        assert_eq!(s.focus, Focus::Pods);

        s.apply_key(key(KeyCode::Char('f')));
        assert!(!s.follow_mode);
        s.apply_key(key(KeyCode::Char('w')));
        assert!(s.wide_logs);
        s.apply_key(key(KeyCode::Char('W')));
        assert!(s.wrap_lines);
        s.apply_key(key(KeyCode::Char('J')));
        assert!(!s.json_mode);
        s.apply_key(key(KeyCode::Char('H')));
        assert!(!s.hide_health_checks);

        assert_eq!(s.timestamp_mode, TimestampMode::Local);
        s.apply_key(key(KeyCode::Char('T')));
        assert_eq!(s.timestamp_mode, TimestampMode::Relative);
        s.apply_key(key(KeyCode::Char('T')));
        assert_eq!(s.timestamp_mode, TimestampMode::Utc);

        s.apply_key(key(KeyCode::Char('q')));
        assert!(s.should_quit);

        let mut s2 = session();
        s2.apply_key(ctrl_key(KeyCode::Char('c')));
        assert!(s2.should_quit);
    }

    #[test]
    fn search_mode_and_filtering() {
        let mut s = session();
        s.log_lines = vec![
            tl("INFO starting up"),
            tl("ERROR db connection refused"),
            tl("WARN retry attempt 1"),
        ];

        s.apply_key(key(KeyCode::Char('/')));
        assert_eq!(s.input_mode, InputMode::Search);
        for c in "errx".chars() {
            s.apply_key(key(KeyCode::Char(c)));
        }
        s.apply_key(key(KeyCode::Backspace));
        assert_eq!(s.search_query, "err");
        s.apply_key(key(KeyCode::Enter));
        assert_eq!(s.input_mode, InputMode::Normal);

        let filtered = s.filtered_log_lines();
        assert_eq!(filtered.len(), 1);
        assert!(filtered[0].line.contains("ERROR"));

        s.apply_key(key(KeyCode::Esc));
        assert!(s.search_query.is_empty());
        assert_eq!(s.filtered_log_lines().len(), 3);
    }

    #[test]
    fn pod_navigation_and_log_scrolling() {
        let mut s = session_with_pods();
        s.apply_key(key(KeyCode::Char('k')));
        assert_eq!(s.pod_list_state.selected(), Some(0));
        s.apply_key(key(KeyCode::Char('j')));
        assert_eq!(s.pod_list_state.selected(), Some(1));
        s.apply_key(key(KeyCode::Char('j')));
        assert_eq!(s.pod_list_state.selected(), Some(1));

        s.focus = Focus::Logs;
        s.log_lines = (0..10).map(|i| tl(&format!("line {i}"))).collect();
        s.log_scroll_offset = 5;
        s.apply_key(key(KeyCode::Char('k')));
        assert!(!s.follow_mode);
        assert_eq!(s.log_scroll_offset, 4);
        s.apply_key(key(KeyCode::Char('g')));
        assert_eq!(s.log_scroll_offset, 0);
        s.apply_key(key(KeyCode::Char('G')));
        assert!(s.follow_mode);
        assert_eq!(s.log_scroll_offset, 9);
    }

    #[test]
    fn context_switch_resets_state_and_emits_exact_effects_without_io() {
        let mut s = session_with_pods();
        s.contexts = vec!["aks-dev".into(), "aks-prod".into()];
        s.namespaces = vec!["default".into(), "prod".into()];
        s.current_namespace = "prod".into();
        s.streams.push(stream_entry("pod-a"));
        s.log_lines.push(tl_src("pod-a", "hello"));

        s.apply_key(key(KeyCode::Char('c')));
        assert_eq!(s.popup, Some(PopupKind::Contexts));
        s.apply_key(key(KeyCode::Char('j')));
        let effects = s.apply_key(key(KeyCode::Enter));

        assert_eq!(s.current_context, "aks-prod");
        assert_eq!(s.current_namespace, "default");
        assert!(s.selected_pod.is_none());
        assert!(s.pods.is_empty());
        assert!(s.namespaces.is_empty());
        assert!(s.log_lines.is_empty());
        assert!(s.streams.is_empty());
        assert!(s.popup.is_none());

        assert_eq!(
            effects,
            vec![
                Effect::CancelAllStreams,
                Effect::LoadNamespaces {
                    context: "aks-prod".into(),
                },
                Effect::WatchPods {
                    context: "aks-prod".into(),
                    namespace: "default".into(),
                },
                Effect::SavePrefs(Prefs {
                    theme: Some(THEMES[0].name.to_owned()),
                    context: Some("aks-prod".into()),
                    namespace: Some("default".into()),
                }),
            ]
        );
    }

    #[test]
    fn expired_azure_credentials_trigger_auth_recovery_once_and_recover() {
        let mut s = session();
        let effects = s.apply_event(AppEvent::Error("AADSTS700082 token expired".into()));
        assert!(s.az_login_in_progress);
        assert_eq!(effects, vec![Effect::StartAzureLogin]);

        // Second auth error while in progress does not spawn a duplicate az login.
        let dup_effects = s.apply_event(AppEvent::Error("HTTP 401 Unauthorized".into()));
        assert!(dup_effects.is_empty());

        // Successful login emits ordered reload effect (invalidate cache then reload contexts).
        let recovery_effects = s.apply_event(AppEvent::AzLoginCompleted(Ok(())));
        assert!(!s.az_login_in_progress);
        assert_eq!(recovery_effects, vec![Effect::ReloadClusterAfterAuth]);

        // Failed login clears flag and logs error with no reload effect.
        s.az_login_in_progress = true;
        let fail_effects = s.apply_event(AppEvent::AzLoginCompleted(Err("exit status 1".into())));
        assert!(!s.az_login_in_progress);
        assert!(fail_effects.is_empty());
        assert!(
            s.log_lines
                .last()
                .expect("error line")
                .line
                .contains("az login failed")
        );
    }

    #[test]
    fn multi_stream_add_cycle_pane_switch_and_remove() {
        let mut s = session_with_pods();
        let start = s.apply_key(key(KeyCode::Enter));
        assert_eq!(start.len(), 2);
        assert_eq!(s.streams.len(), 1);
        assert_eq!(s.stream_mode, StreamMode::Single);

        // Move to pod-b and add stream with M.
        s.apply_key(key(KeyCode::Char('j')));
        let add = s.apply_key(key(KeyCode::Char('M')));
        assert_eq!(s.streams.len(), 2);
        assert_eq!(s.stream_mode, StreamMode::Merged);
        assert!(matches!(
            add.as_slice(),
            [Effect::StartLogStream { pod_name, .. }] if pod_name == "pod-b"
        ));

        // Cycle Merged -> Split -> Single -> Merged.
        s.apply_key(key(KeyCode::Char('V')));
        assert_eq!(s.stream_mode, StreamMode::Split);
        s.apply_key(key(KeyCode::Char('2')));
        assert_eq!(s.active_pane, 1);
        s.apply_key(key(KeyCode::Char('3'))); // guarded: only 2 streams
        assert_eq!(s.active_pane, 1);

        // Follow toggle in split mode only affects active pane.
        s.apply_key(key(KeyCode::Char('f')));
        assert!(s.streams[0].view.follow_mode);
        assert!(!s.streams[1].view.follow_mode);

        // Remove last stream returns to Single and emits CancelLogStream.
        let removed = s.apply_key(key(KeyCode::Char('X')));
        assert_eq!(s.streams.len(), 1);
        assert_eq!(s.stream_mode, StreamMode::Single);
        assert_eq!(s.active_pane, 0);
        assert_eq!(
            removed,
            vec![Effect::CancelLogStream {
                pod_name: "pod-b".into()
            }]
        );
    }

    #[test]
    fn health_check_and_time_range_filtering() {
        let mut s = session();
        let now: Timestamp = "2026-03-06T10:15:00Z".parse().expect("valid ts");
        let recent = "2026-03-06T10:10:00Z INFO healthy request";
        s.log_lines = vec![
            tl("2020-01-01T00:00:00Z INFO very old line"),
            tl("2026-03-06T10:12:00Z GET /healthz 200 kube-probe/1.32"),
            tl(recent),
            tl("plain line without timestamp"),
        ];

        // Health checks hidden by default.
        assert_eq!(s.filtered_log_lines_at(now).len(), 3);

        // Time range Last 15m drops 2020 line, keeps recent & unparseable.
        s.time_range = TimeRange::Last(Duration::from_secs(15 * 60));
        let filtered = s.filtered_log_lines_at(now);
        assert_eq!(filtered.len(), 2);
        assert!(filtered.iter().any(|l| l.line == recent));

        // Disabling health filter reveals kube-probe line.
        s.hide_health_checks = false;
        assert_eq!(s.filtered_log_lines_at(now).len(), 3);
    }

    #[test]
    fn export_key_opens_popup_in_json_mode_or_emits_effect_directly() {
        let mut s = session_with_pods();
        s.log_lines.push(tl_src("pod-a", "hello"));
        s.streams.push(stream_entry("pod-a"));

        // JSON mode ON -> opens picker.
        assert!(s.apply_key(key(KeyCode::Char('E'))).is_empty());
        assert_eq!(s.popup, Some(PopupKind::ExportFormat));

        // Confirm first option (PlainText) -> emits ExportLogs effect.
        let effects = s.apply_key(key(KeyCode::Enter));
        assert!(
            matches!(effects.as_slice(), [Effect::ExportLogs(req)] if req.format == ExportFormat::PlainText)
        );

        // JSON mode OFF -> exports directly without popup.
        s.json_mode = false;
        let direct = s.apply_key(key(KeyCode::Char('E')));
        assert!(s.popup.is_none());
        assert!(matches!(direct.as_slice(), [Effect::ExportLogs(_)]));

        // Empty logs -> logs info message and emits no effect.
        s.log_lines.clear();
        let empty = s.apply_key(key(KeyCode::Char('E')));
        assert!(empty.is_empty());
        assert!(s.log_lines[0].line.contains("Nothing to export"));
    }

    #[test]
    fn theme_cycle_emits_save_prefs_without_touching_disk() {
        let mut s = session();
        let effects = s.apply_key(key(KeyCode::Char('t')));
        assert_eq!(s.theme_index, 1);
        assert_eq!(
            effects,
            vec![Effect::SavePrefs(Prefs {
                theme: Some(THEMES[1].name.to_owned()),
                context: None,
                namespace: Some("default".into()),
            })]
        );
    }

    #[test]
    fn log_line_strips_ansi_and_enforces_cap() {
        let mut s = session();
        s.apply_event(AppEvent::LogLine(
            "pod-a".into(),
            "\x1b[32mINFO\x1b[0m booted".into(),
        ));
        assert_eq!(s.log_lines[0].line, "INFO booted");

        for i in 0..50_005 {
            s.apply_event(AppEvent::LogLine("pod-a".into(), format!("line {i}")));
        }
        assert!(s.log_lines.len() <= 50_000);
    }

    #[test]
    fn pods_updated_preserves_selection_by_name_and_handles_removal() {
        let mut s = session_with_pods();
        s.pod_list_state.select(Some(1)); // pod-b

        // New pod prepended: pod-b moves to index 2.
        s.apply_event(AppEvent::PodsUpdated(vec![
            PodInfo {
                name: "pod-0".into(),
                status: "Running".into(),
                ready: "1/1".into(),
                restarts: 0,
                containers: vec!["c".into()],
            },
            s.pods[0].clone(),
            s.pods[1].clone(),
        ]));
        assert_eq!(s.pod_list_state.selected(), Some(2));

        // Selected pod removed: falls back to index 0.
        s.apply_event(AppEvent::PodsUpdated(vec![s.pods[0].clone()]));
        assert_eq!(s.pod_list_state.selected(), Some(0));

        // Empty list clears selection.
        s.apply_event(AppEvent::PodsUpdated(vec![]));
        assert_eq!(s.pod_list_state.selected(), None);
    }

    #[test]
    fn stale_namespaces_discarded_and_saved_prefs_applied() {
        let mut s = WorkspaceSession::with_prefs(Prefs {
            theme: Some(THEMES[1].name.to_owned()),
            context: Some("ctx-saved".into()),
            namespace: Some("staging".into()),
        });
        assert_eq!(s.theme_index, 1);

        let effects = s.apply_event(AppEvent::ContextsLoaded(
            vec!["ctx-default".into(), "ctx-saved".into()],
            "ctx-default".into(),
        ));
        assert_eq!(s.current_context, "ctx-saved");
        assert_eq!(effects.len(), 2);

        // Stale context namespaces ignored.
        s.apply_event(AppEvent::NamespacesLoaded(
            "ctx-default".into(),
            vec!["wrong".into()],
        ));
        assert!(s.namespaces.is_empty());

        // Matching context preserves saved namespace (already current_namespace -> no redundant WatchPods).
        let effects = s.apply_event(AppEvent::NamespacesLoaded(
            "ctx-saved".into(),
            vec!["default".into(), "staging".into()],
        ));
        assert_eq!(s.current_namespace, "staging");
        assert!(effects.is_empty());

        // Fallback when current namespace disappears emits WatchPods for the new namespace.
        let fallback_effects = s.apply_event(AppEvent::NamespacesLoaded(
            "ctx-saved".into(),
            vec!["alpha".into(), "beta".into()],
        ));
        assert_eq!(s.current_namespace, "alpha");
        assert_eq!(
            fallback_effects,
            vec![Effect::WatchPods {
                context: "ctx-saved".into(),
                namespace: "alpha".into(),
            }]
        );
    }

    #[test]
    fn filtered_log_lines_for_pane_includes_system_and_matching_source() {
        let mut s = session();
        s.streams = vec![stream_entry("pod-a"), stream_entry("pod-b")];
        s.log_lines = vec![
            tl_src("pod-a", "a1"),
            tl_src("pod-b", "b1"),
            tl("[INFO] system notice"),
        ];

        let pane0 = s.filtered_log_lines_for_pane(0);
        assert_eq!(pane0.len(), 2);
        assert_eq!(pane0[0].line, "a1");
        assert_eq!(pane0[1].line, "[INFO] system notice");
    }

    #[test]
    fn timestamp_and_time_range_labels() {
        assert_eq!(TimestampMode::Utc.label(), "UTC");
        assert_eq!(TimestampMode::Local.label(), "Local");
        assert_eq!(TimestampMode::Relative.label(), "Relative");
        assert_eq!(TimeRange::All.label(), "All");
        assert_eq!(
            TimeRange::Last(Duration::from_secs(15 * 60)).label(),
            "Last 15m"
        );
        assert_eq!(TimeRange::Last(Duration::from_secs(42)).label(), "Custom");
    }
}
