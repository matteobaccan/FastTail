// FastTail -- Ultra-fast multi-stream log monitor and tail viewer.
// Copyright (c) Matteo Baccan -- https://github.com/matteobaccan/FastTail
// SPDX-License-Identifier: MIT

use crate::actions::ActionId;
use crate::auto_highlight::{TokenKind, TokenKinds};
use crate::collapse::CollapsedRow;
use crate::color::Rgba;
use crate::config::push_search_history;
use crate::external_tools::{ExternalTool, ToolRunner};
use crate::filter_preset::{FilterPreset, FilterState, PresetLabel};
use crate::i18n::{t, Language};
use crate::paths::{paths_equal, paths_equal_fast};
use crate::scan_job::MAX_FILTER_TERMS;
use crate::tail_engine::{
    CaretStep, CharSelection, HighlightRule, HighlightSpan, HighlightStyle, QuickLabel,
    SearchScope, SpanStyle, TailEngine, TimeDelta, MAX_LINE_BYTES,
};
use crate::theme::CyberTheme;
use crate::wrap_layout::{
    anchor_center, anchor_to_bottom, fill_from, layout_slice, walk_anchor, WrapAnchor, WrapScroll,
};
use egui::{Color32, RichText, ScrollArea, Stroke, Ui, WidgetText};
use egui_dock::TabViewer;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How long to wait after the last keystroke before rescanning the file for matches.
const SEARCH_DEBOUNCE: Duration = Duration::from_millis(150);

/// Virtual width of the horizontal scroll canvas, far beyond the widest line the renderer
/// can produce (lines are capped at MAX_LINE_BYTES). Keeps the right edge of the scroll
/// content beyond any real line so horizontal scrolling is effectively unlimited.
const HORIZONTAL_SCROLL_EXTENT: f32 = MAX_LINE_BYTES as f32 * 16.0;

/// Finds the engine backing `path`: exact match first, then a cheap case-insensitive
/// comparison, then a canonicalized one, so tabs restored from an older layout with a
/// differently-cased path still resolve to their engine.
fn find_engine_index(engines: &[TailEngine], path: &Path) -> Option<usize> {
    engines
        .iter()
        .position(|e| e.path == path)
        .or_else(|| engines.iter().position(|e| paths_equal_fast(&e.path, path)))
        .or_else(|| engines.iter().position(|e| paths_equal(&e.path, path)))
}

use crate::log_level::LogLevel;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FastTailTab {
    LogStream(PathBuf),
    Filters,
    Highlights,
    Settings,
    /// Results of a search across every open stream (`find_all`); never saved in the
    /// dock layout.
    FindResults,
    /// The session's scratchpad (`ui::scratchpad`); saved in the layout.
    Scratchpad,
    /// Two lines or two lists of lines compared (`ui::compare_tab`); never saved.
    Compare,
    /// Statistics of a field of a stream (`ui::stats_tab`); never saved.
    Statistics(PathBuf),
    /// Operations of a stream as a Gantt view (`ui::operations_tab`); never saved.
    Operations(PathBuf),
    /// Queries over a stream (`ui::query_tab`); never saved.
    Query(PathBuf),
    /// The patterns of a stream (`ui::patterns_tab`); never saved.
    Patterns(PathBuf),
    /// A span of a stream's timeline explained (`ui::explain_tab`); never saved.
    Explain(PathBuf),
}

pub struct DockContext<'a> {
    pub engines: &'a mut Vec<TailEngine>,
    pub open_files: &'a mut Vec<PathBuf>,
    pub theme: &'a mut CyberTheme,
    pub language: &'a mut Language,
    pub global_rules: &'a mut Vec<HighlightRule>,
    pub screensaver_enabled: &'a mut bool,
    pub screensaver_timeout_mins: &'a mut u32,
    pub telemetry_enabled: &'a mut bool,
    pub sound_enabled: &'a mut bool,
    pub borderless: &'a mut bool,
    /// Line-number column of new streams (Settings); each stream keeps its own switch.
    pub show_line_numbers: &'a mut bool,
    pub font_size: &'a mut f32,
    /// Colour rows by detected log level when no highlight rule matches (Settings).
    pub level_colors: &'a mut bool,
    /// Automatic token highlighting and its kinds (Settings).
    pub auto_highlight: &'a mut bool,
    pub auto_highlight_kinds: &'a mut TokenKinds,
    pub size_unit: &'a mut crate::tail_engine::SizeUnit,
    pub search_history: &'a mut Vec<String>,
    pub tab_closed: &'a mut bool,
    pub test_screensaver: &'a mut bool,
    /// PIN lock (Settings): master switch, scrambled PIN and a "lock right now" request.
    /// Follow the OS language instead of the stored one (Settings language row).
    pub language_auto: &'a mut bool,
    pub lock_enabled: &'a mut bool,
    pub lock_pin: &'a mut String,
    pub lock_now: &'a mut bool,
    /// Quick colour labels (Ctrl+Shift+1..9), shared by every stream; `labels_changed` asks
    /// the app to push them to the engines again.
    pub quick_labels: &'a mut Vec<QuickLabel>,
    pub labels_changed: &'a mut bool,
    /// External tools (Settings editor, row context menu, stream menu) and the runner
    /// that spawns them and counts dropped rule-bound runs.
    pub external_tools: &'a mut Vec<ExternalTool>,
    pub tool_runner: &'a mut ToolRunner,
    /// Stream shown in the focused dock leaf: the only one that handles search shortcuts.
    pub focused_stream: Option<PathBuf>,
    /// Search results pane and overview strip preferences, shared by every stream.
    pub search_view: &'a mut SearchViewPrefs,
    /// Time delta column of new streams and the gap threshold, shared by every stream.
    pub time_delta: &'a mut TimeDeltaPrefs,
    /// Search across every open stream, shown by the Find results tab.
    pub find_all: &'a mut crate::find_all::FindAllSession,
    pub scratchpad: &'a mut crate::ui::scratchpad::Scratchpad,
    pub compare: &'a mut Option<crate::ui::compare_tab::CompareView>,
    /// The Query tab's history, and the query just run (to remember).
    pub query_history: &'a [String],
    pub query_ran: &'a mut Option<String>,
    /// Named filter presets (global preferences) and what the stream bars asked about
    /// them this frame.
    pub filter_presets: &'a mut Vec<FilterPreset>,
    pub preset_events: &'a mut PresetEvents,
    /// A stream action run from the command palette and the stream it targets (the one
    /// focused when the palette opened); taken by that stream when it is drawn.
    pub palette_action: Option<(PathBuf, ActionId)>,
    pub markdown_caches: &'a mut MarkdownCaches,
}

/// Layout caches of the Markdown view (images, links, code blocks), one per stream path.
/// GUI state: the engine stays free of egui.
pub type MarkdownCaches = std::collections::HashMap<PathBuf, egui_commonmark::CommonMarkCache>;

/// Requests from the presets menus and the term buttons, handled by the app after the
/// dock is drawn (the dock itself handles "apply to all open streams").
#[derive(Debug, Default)]
pub struct PresetEvents {
    /// The presets changed: `fasttail.ini` is saved.
    pub changed: bool,
    /// Apply this preset to every open stream.
    pub apply_to_all: Option<FilterPreset>,
    /// Open the Filters window on this stream (its term rows, the preset manager).
    pub open_filters: Option<PathBuf>,
}

/// Search results pane (open flag, height), overview strip switch and the timeline
/// histogram's search lane, global preferences persisted in `fasttail.ini` and applied
/// to every stream (the histogram itself is opened per stream).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SearchViewPrefs {
    pub search_pane: bool,
    pub search_pane_height: f32,
    pub overview_strip: bool,
    pub timeline_search_lane: bool,
}

impl Default for SearchViewPrefs {
    fn default() -> Self {
        Self {
            search_pane: false,
            search_pane_height: DEFAULT_SEARCH_PANE_HEIGHT,
            overview_strip: true,
            timeline_search_lane: true,
        }
    }
}

/// Time delta column preferences in `fasttail.ini` (Settings): whether a new stream
/// starts with the column shown (each stream then keeps its own `Δt` switch, see
/// `TailEngine::show_time_delta`), and the gap from which a delta is drawn in the accent
/// colour, shared by every stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeDeltaPrefs {
    pub show: bool,
    /// Milliseconds; 0 turns the tint off.
    pub gap_ms: u64,
}

impl Default for TimeDeltaPrefs {
    fn default() -> Self {
        Self {
            show: false,
            gap_ms: DEFAULT_TIME_DELTA_GAP_MS,
        }
    }
}

pub use crate::config::DEFAULT_TIME_DELTA_GAP_MS;
/// Width of the time delta column, in characters: `-59:59.999` and a space.
const TIME_DELTA_CHARS: f32 = 11.0;

pub use crate::config::DEFAULT_SEARCH_PANE_HEIGHT;
/// The results pane never gets smaller than this, nor leaves the rows less than this.
const MIN_SEARCH_PANE_HEIGHT: f32 = 60.0;
const MIN_ROWS_HEIGHT: f32 = 80.0;

/// Keyboard target of a stream's search results pane (see `hit_list`).
pub fn search_pane_id(engine: &TailEngine) -> egui::Id {
    egui::Id::unique("search_pane").with(&engine.path)
}

/// "first 1,000,000 listed": the note of a search that matched more lines than it keeps.
fn capped_note(lang: Language) -> String {
    t(lang, "search_capped").replace(
        "{n}",
        &group_thousands(crate::tail_engine::MAX_SEARCH_MATCHES),
    )
}

/// `1234567` as `1,234,567`.
pub fn group_thousands(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

pub use crate::workspace::tool_context_for_row;

pub use crate::paths::create_export_file;

/// Runs a tool on a row from a user gesture; a spawn failure becomes a stream notice.
pub fn run_tool_on_row(
    engine: &mut TailEngine,
    tool: &ExternalTool,
    runner: &mut ToolRunner,
    row: usize,
    lang: Language,
) {
    let Some(ctx) = tool_context_for_row(engine, row) else {
        return;
    };
    if let Err(err) = runner.run_manual(tool, &ctx) {
        engine.view_notice = Some(format!("{}: {err}", t(lang, "ext_tool_run_failed")));
    }
}

pub struct FastTailTabViewer<'a> {
    pub ctx: DockContext<'a>,
}

impl<'a> TabViewer for FastTailTabViewer<'a> {
    type Tab = FastTailTab;

    fn id(&mut self, tab: &mut Self::Tab) -> egui::Id {
        egui::Id::unique(&*tab)
    }

    fn title(&mut self, tab: &mut Self::Tab) -> WidgetText {
        match tab {
            FastTailTab::LogStream(path) => {
                let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("log");
                if let Some((idx, engine)) =
                    find_engine_index(self.ctx.engines, path).map(|i| (i, &self.ctx.engines[i]))
                {
                    let watch_icon = if engine.is_watching { "▶" } else { "■" };
                    let data_dot = if engine.has_new_data { "●" } else { "○" };
                    // Pattern stream: the tab names the pattern and the file it resolves to;
                    // a zip entry names the archive and the entry.
                    let file_name = match engine.current_file_name() {
                        _ if engine.derived.is_some() => {
                            format!("⧉ {}", crate::find_all::stream_name(engine))
                        }
                        _ if engine.merged.is_some() => {
                            format!("⋈ {}", crate::find_all::stream_name(engine))
                        }
                        Some(current) if engine.is_pattern() => {
                            format!("{file_name} ▸ {current}")
                        }
                        _ => match &engine.compressed {
                            Some(c) => c.title(),
                            None if engine.is_stdin() => {
                                crate::stdin_source::STDIN_TITLE.to_string()
                            }
                            None if engine.source_title().is_some() => {
                                engine.source_title().unwrap_or_default()
                            }
                            None => file_name.to_string(),
                        },
                    };
                    // Background-tab activity badge: lines appended since the tab was last shown
                    let badge = if !engine.displayed && engine.unseen_lines > 0 {
                        if engine.unseen_lines > 999 {
                            " [999+]".to_string()
                        } else {
                            format!(" [{}]", engine.unseen_lines)
                        }
                    } else {
                        String::new()
                    };
                    let title_text = format!(
                        "[#{}] {} {} {}{}",
                        idx + 1,
                        watch_icon,
                        file_name,
                        data_dot,
                        badge
                    );
                    if !badge.is_empty() {
                        let color = match engine.unseen_severity {
                            2 => self.ctx.theme.warn_color(),
                            1 => self.ctx.theme.accent_color(),
                            _ => self.ctx.theme.secondary_accent(),
                        };
                        return WidgetText::from(
                            RichText::new(title_text).monospace().strong().color(color),
                        );
                    }
                    if engine.has_new_data {
                        WidgetText::from(
                            RichText::new(title_text)
                                .monospace()
                                .strong()
                                .color(self.ctx.theme.warn_color()),
                        )
                    } else if !engine.is_watching {
                        WidgetText::from(
                            RichText::new(title_text)
                                .monospace()
                                .color(self.ctx.theme.warn_color()),
                        )
                    } else {
                        // Normal tabs: do not override text color, allowing egui_dock
                        // to apply dock_style.tab.active.text_color (neon accent) vs inactive (dim)
                        WidgetText::from(RichText::new(title_text).monospace().strong())
                    }
                } else {
                    WidgetText::from(
                        RichText::new(format!(
                            "{} ({})",
                            file_name,
                            t(*self.ctx.language, "closed")
                        ))
                        .monospace(),
                    )
                }
            }
            FastTailTab::Filters => WidgetText::from(
                RichText::new(format!("🔍 {}", t(*self.ctx.language, "filters")))
                    .monospace()
                    .strong(),
            ),
            FastTailTab::Highlights => WidgetText::from(
                RichText::new(format!("⚡ {}", t(*self.ctx.language, "highlight_rules")))
                    .monospace()
                    .strong(),
            ),
            FastTailTab::Settings => WidgetText::from(
                RichText::new(format!("⚙️ {}", t(*self.ctx.language, "settings")))
                    .monospace()
                    .strong(),
            ),
            FastTailTab::FindResults => {
                let busy = if self.ctx.find_all.is_active() {
                    " ⏳"
                } else {
                    ""
                };
                WidgetText::from(
                    RichText::new(format!(
                        "🔎 {}{busy}",
                        t(*self.ctx.language, "find_results_title")
                    ))
                    .monospace()
                    .strong(),
                )
            }
            FastTailTab::Query(path) => WidgetText::from(
                RichText::new(crate::ui::query_tab::title(
                    find_engine_index(self.ctx.engines, path).map(|i| &self.ctx.engines[i]),
                    *self.ctx.language,
                ))
                .monospace()
                .strong(),
            ),
            FastTailTab::Explain(path) => WidgetText::from(
                RichText::new(crate::ui::explain_tab::title(
                    find_engine_index(self.ctx.engines, path).map(|i| &self.ctx.engines[i]),
                    *self.ctx.language,
                ))
                .monospace()
                .strong(),
            ),
            FastTailTab::Patterns(path) => WidgetText::from(
                RichText::new(crate::ui::patterns_tab::title(
                    find_engine_index(self.ctx.engines, path).map(|i| &self.ctx.engines[i]),
                    *self.ctx.language,
                ))
                .monospace()
                .strong(),
            ),
            FastTailTab::Operations(path) => WidgetText::from(
                RichText::new(crate::ui::operations_tab::title(
                    find_engine_index(self.ctx.engines, path).map(|i| &self.ctx.engines[i]),
                    *self.ctx.language,
                ))
                .monospace()
                .strong(),
            ),
            FastTailTab::Statistics(path) => WidgetText::from(
                RichText::new(crate::ui::stats_tab::title(
                    find_engine_index(self.ctx.engines, path).map(|i| &self.ctx.engines[i]),
                    *self.ctx.language,
                ))
                .monospace()
                .strong(),
            ),
            FastTailTab::Compare => WidgetText::from(
                RichText::new(format!("⇄ {}", t(*self.ctx.language, "compare_title")))
                    .monospace()
                    .strong(),
            ),
            FastTailTab::Scratchpad => {
                let dirty = if self.ctx.scratchpad.is_dirty() {
                    " *"
                } else {
                    ""
                };
                WidgetText::from(
                    RichText::new(format!(
                        "🗒 {}{dirty}",
                        t(*self.ctx.language, "scratch_title")
                    ))
                    .monospace()
                    .strong(),
                )
            }
        }
    }

    fn ui(&mut self, ui: &mut Ui, tab: &mut Self::Tab) {
        match tab {
            FastTailTab::LogStream(path) => {
                let mut new_size_unit = None;
                let engine_idx = find_engine_index(self.ctx.engines, path);
                let is_focused = self
                    .ctx
                    .focused_stream
                    .as_deref()
                    .map(|f| paths_equal_fast(f, path))
                    .unwrap_or(false);
                if let Some(engine) = engine_idx.map(|i| &mut self.ctx.engines[i]) {
                    // Mark new data as viewed/cleared; the tab is on screen this frame
                    engine.has_new_data = false;
                    engine.mark_seen();
                    let palette_action = match &self.ctx.palette_action {
                        Some((target, id)) if paths_equal_fast(target, path) => {
                            let id = *id;
                            self.ctx.palette_action = None;
                            Some(id)
                        }
                        _ => None,
                    };
                    // Each engine owns its own search query so the find box is per-tab
                    let mut search_query = std::mem::take(&mut engine.search_query);
                    render_log_stream(
                        ui,
                        engine,
                        self.ctx.theme,
                        *self.ctx.language,
                        &mut search_query,
                        self.ctx.search_history,
                        *self.ctx.sound_enabled,
                        *self.ctx.font_size,
                        *self.ctx.level_colors,
                        &mut new_size_unit,
                        is_focused,
                        self.ctx.quick_labels,
                        self.ctx.labels_changed,
                        self.ctx.external_tools,
                        self.ctx.tool_runner,
                        self.ctx.search_view,
                        self.ctx.time_delta.gap_ms,
                        self.ctx.filter_presets,
                        self.ctx.preset_events,
                        palette_action,
                        self.ctx.markdown_caches,
                    );
                    engine.search_query = search_query;
                } else {
                    ui.label(t(*self.ctx.language, "no_file_open"));
                }
                // "Apply to all open streams" from the presets menu of this stream.
                if let Some(preset) = self.ctx.preset_events.apply_to_all.take() {
                    for eng in self.ctx.engines.iter_mut() {
                        preset.apply_to(eng);
                    }
                }
                if let Some(unit) = new_size_unit {
                    *self.ctx.size_unit = unit;
                    for eng in self.ctx.engines.iter_mut() {
                        eng.size_unit = unit;
                    }
                }
            }
            FastTailTab::Filters => {
                render_filters_content(
                    ui,
                    self.ctx.engines,
                    self.ctx.filter_presets,
                    self.ctx.preset_events,
                    None,
                    self.ctx.theme,
                    *self.ctx.language,
                );
            }
            FastTailTab::Highlights => {
                render_highlights_content(
                    ui,
                    self.ctx.global_rules,
                    self.ctx.engines,
                    self.ctx.theme,
                    *self.ctx.language,
                );
            }
            FastTailTab::Settings => {
                render_settings_content(
                    ui,
                    self.ctx.theme,
                    self.ctx.language,
                    self.ctx.screensaver_enabled,
                    self.ctx.screensaver_timeout_mins,
                    self.ctx.test_screensaver,
                    self.ctx.telemetry_enabled,
                    self.ctx.sound_enabled,
                    self.ctx.borderless,
                    self.ctx.show_line_numbers,
                    self.ctx.font_size,
                    self.ctx.level_colors,
                    self.ctx.auto_highlight,
                    self.ctx.auto_highlight_kinds,
                    self.ctx.external_tools,
                    self.ctx.global_rules,
                    self.ctx.tool_runner,
                    self.ctx.language_auto,
                    self.ctx.lock_enabled,
                    self.ctx.lock_pin,
                    self.ctx.lock_now,
                    &mut self.ctx.search_view.overview_strip,
                    self.ctx.time_delta,
                );
            }
            FastTailTab::FindResults => {
                crate::ui::find_results::render_find_results(
                    ui,
                    self.ctx.find_all,
                    self.ctx.engines,
                    self.ctx.theme,
                    *self.ctx.language,
                    *self.ctx.font_size,
                    *self.ctx.level_colors,
                );
            }
            FastTailTab::Statistics(path) => {
                let engine =
                    find_engine_index(self.ctx.engines, path).map(|i| &mut self.ctx.engines[i]);
                crate::ui::stats_tab::render(ui, engine, self.ctx.theme, *self.ctx.language);
            }
            FastTailTab::Operations(path) => {
                let engine =
                    find_engine_index(self.ctx.engines, path).map(|i| &mut self.ctx.engines[i]);
                crate::ui::operations_tab::render(ui, engine, self.ctx.theme, *self.ctx.language);
            }
            FastTailTab::Patterns(path) => {
                let engine =
                    find_engine_index(self.ctx.engines, path).map(|i| &mut self.ctx.engines[i]);
                crate::ui::patterns_tab::render(ui, engine, self.ctx.theme, *self.ctx.language);
            }
            FastTailTab::Explain(path) => {
                let engine =
                    find_engine_index(self.ctx.engines, path).map(|i| &mut self.ctx.engines[i]);
                crate::ui::explain_tab::render(ui, engine, self.ctx.theme, *self.ctx.language);
            }
            FastTailTab::Query(path) => {
                let engine =
                    find_engine_index(self.ctx.engines, path).map(|i| &mut self.ctx.engines[i]);
                let out = crate::ui::query_tab::render(
                    ui,
                    engine,
                    self.ctx.query_history,
                    self.ctx.theme,
                    *self.ctx.language,
                );
                if let Some(q) = out.ran {
                    *self.ctx.query_ran = Some(q);
                }
            }
            FastTailTab::Compare => {
                crate::ui::compare_tab::render(
                    ui,
                    self.ctx.compare,
                    self.ctx.theme,
                    *self.ctx.language,
                    *self.ctx.font_size,
                );
            }
            FastTailTab::Scratchpad => {
                crate::ui::scratchpad::render(
                    ui,
                    self.ctx.scratchpad,
                    self.ctx.theme,
                    *self.ctx.language,
                    *self.ctx.font_size,
                );
            }
        }
    }

    fn on_tab_button(&mut self, tab: &mut Self::Tab, response: &egui::Response) {
        // A compressed stream: the tab tooltip names the archive (and the entry).
        if let FastTailTab::LogStream(path) = tab {
            // A derived stream: its source and the frozen filter.
            if let Some(d) = find_engine_index(self.ctx.engines, path)
                .and_then(|i| self.ctx.engines[i].derived.as_ref())
            {
                let tip = format!(
                    "{}\n{}\n{}",
                    t(*self.ctx.language, "filter_tab_tip"),
                    d.source.display(),
                    d.filter.describe()
                );
                response.clone().on_hover_text(tip);
            }
            if let Some(c) = find_engine_index(self.ctx.engines, path)
                .and_then(|i| self.ctx.engines[i].compressed.as_ref())
            {
                let mut tip = c.archive.display().to_string();
                if let Some(entry) = &c.entry {
                    tip.push_str(&format!("\n› {entry}"));
                }
                response.clone().on_hover_text(tip);
            }
            // Standard input: the tooltip says where it is spooled.
            if let Some(s) = find_engine_index(self.ctx.engines, path)
                .and_then(|i| self.ctx.engines[i].stdin.as_ref())
            {
                let tip = t(*self.ctx.language, "stdin_footer")
                    .replace("{path}", &s.spool_path().display().to_string());
                response.clone().on_hover_text(tip);
            }
        }
    }

    fn on_close(&mut self, tab: &mut Self::Tab) -> egui_dock::tab_viewer::OnCloseResponse {
        match tab {
            FastTailTab::LogStream(path) => {
                self.ctx.open_files.retain(|p| !paths_equal_fast(p, path));
                self.ctx
                    .engines
                    .retain(|e| !paths_equal_fast(&e.path, path));
                *self.ctx.tab_closed = true;
            }
            FastTailTab::FindResults => {
                // Closing the results cancels every search job.
                self.ctx.find_all.close();
            }
            FastTailTab::Compare => *self.ctx.compare = None,
            FastTailTab::Statistics(path) => {
                if let Some(i) = find_engine_index(self.ctx.engines, path) {
                    self.ctx.engines[i].close_stats();
                }
            }
            FastTailTab::Operations(path) => {
                if let Some(i) = find_engine_index(self.ctx.engines, path) {
                    self.ctx.engines[i].close_operations();
                }
            }
            FastTailTab::Query(path) => {
                if let Some(i) = find_engine_index(self.ctx.engines, path) {
                    self.ctx.engines[i].stop_query();
                }
            }
            FastTailTab::Patterns(path) => {
                // The pattern filter stays (its chip clears it); the learning stops.
                if let Some(i) = find_engine_index(self.ctx.engines, path) {
                    self.ctx.engines[i].close_patterns();
                }
            }
            FastTailTab::Explain(path) => {
                if let Some(i) = find_engine_index(self.ctx.engines, path) {
                    self.ctx.engines[i].close_explain();
                }
            }
            _ => {
                *self.ctx.tab_closed = true;
            }
        }
        egui_dock::tab_viewer::OnCloseResponse::Close
    }
}

/// Background of the text of the current search hit.
const SEARCH_ACTIVE_BG: Color32 = Color32::from_rgb(0, 255, 230);
/// Background of the text of the other search hits.
const SEARCH_MATCH_BG: Color32 = Color32::from_rgb(255, 230, 0);

#[cfg(test)]
use crate::export_html::cell_spans;
pub(crate) use crate::export_html::{cell_spans_with, level_fallback};
/// Background of the text of the rows a multi-line hit continues on.
const SEARCH_CONT_BG: Color32 = Color32::from_rgb(255, 242, 150);

/// The marker column shown while a search is active: `▶` on the current hit, `●` on the
/// other hits, and a blank of the same width elsewhere so rows never shift.
#[allow(clippy::too_many_arguments)]
fn search_marker_label(
    ui: &mut Ui,
    theme: &CyberTheme,
    font_size: f32,
    matches: bool,
    is_active: bool,
    bookmark: BookmarkMark,
    context: bool,
    continues: bool,
) -> egui::Rect {
    let (glyph, color) = marker_glyph(theme, matches, is_active, bookmark, context, continues);
    ui.label(
        RichText::new(format!("{glyph} "))
            .monospace()
            .strong()
            .size(font_size)
            .color(color),
    )
    .rect
}

/// How a row is bookmarked, for its marker: manually (`★`, `✏` with a note), only
/// automatically by a rule (`☆`), or not at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BookmarkMark {
    None,
    Manual,
    Note,
    Auto,
}

impl BookmarkMark {
    fn of(engine: &TailEngine, line: usize) -> Self {
        if engine.bookmarks.contains(&line) {
            if engine.bookmark_note(line).is_some() {
                BookmarkMark::Note
            } else {
                BookmarkMark::Manual
            }
        } else if engine.is_auto_bookmark(line) {
            BookmarkMark::Auto
        } else {
            BookmarkMark::None
        }
    }

    /// The mark of row `row`, whose first line is `line`: the line's own, else, on a
    /// collapsed group's row, that of a line the group hides (a manual one first).
    fn of_row(engine: &TailEngine, row: usize, line: usize) -> Self {
        match Self::of(engine, line) {
            BookmarkMark::None => match engine.hidden_bookmark(row) {
                Some((hidden, true)) => Self::of(engine, hidden),
                Some((_, false)) => BookmarkMark::Auto,
                None => BookmarkMark::None,
            },
            own => own,
        }
    }
}

/// Shows the note of a bookmarked row while the pointer is over its marker; the row's
/// click target lies on top, so its response carries the tooltip.
fn note_tooltip(
    ui: &Ui,
    engine: &TailEngine,
    line: usize,
    marker: egui::Rect,
    row: egui::Response,
) {
    if let Some(note) = engine.bookmark_note(line) {
        if row.hovered() && ui.rect_contains_pointer(marker) {
            let tags = engine.bookmark_tags(line);
            if tags.is_empty() {
                row.on_hover_text(note);
            } else {
                // The tags under the note, as chips (`#tag` in CTRL + G jumps to them).
                row.on_hover_ui(|ui| {
                    ui.label(note);
                    ui.horizontal_wrapped(|ui| {
                        for tag in tags {
                            egui::Frame::new()
                                .fill(ui.visuals().selection.bg_fill.gamma_multiply(0.5))
                                .corner_radius(4.0)
                                .inner_margin(egui::Margin::symmetric(4, 1))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new(format!("#{tag}")).monospace().size(11.0),
                                    );
                                });
                        }
                    });
                });
            }
        }
    }
}

/// Row tint for search hits, the selection and bookmarks; search tints win over the
/// selection tint, which wins over the bookmark tint. A row a multi-line hit `continues`
/// on gets a lighter tint than the hit's first row.
fn row_tint(
    theme: &CyberTheme,
    matches: bool,
    is_active: bool,
    selected: bool,
    bookmarked: bool,
    continues: bool,
) -> Option<Color32> {
    if !matches && !is_active && !selected && !bookmarked {
        return None;
    }
    let (base, alpha) = if is_active {
        (theme.accent_color(), 70)
    } else if matches && continues {
        (theme.warn_color(), 18)
    } else if matches {
        (theme.warn_color(), 40)
    } else if selected {
        (theme.secondary_accent(), 60)
    } else {
        (theme.secondary_accent(), 28)
    };
    Some(Color32::from_rgba_unmultiplied(
        base.r, base.g, base.b, alpha,
    ))
}

/// Marker glyph and colour of a row: ◆ the line shown in context, ▶ current hit, ● other
/// hits, ┃ the rows a multi-line hit `continues` on, ★ bookmark (✏ with a note, ☆
/// automatic), blank otherwise.
fn marker_glyph(
    theme: &CyberTheme,
    matches: bool,
    is_active: bool,
    bookmark: BookmarkMark,
    context: bool,
    continues: bool,
) -> (&'static str, Color32) {
    if context {
        ("◆", theme.warn_color().into())
    } else if matches && continues {
        let c = if is_active {
            theme.accent_color()
        } else {
            theme.warn_color()
        };
        ("┃", c.into())
    } else if is_active {
        ("▶", theme.accent_color().into())
    } else if matches {
        ("●", theme.warn_color().into())
    } else {
        match bookmark {
            BookmarkMark::Manual => ("★", theme.secondary_accent().into()),
            BookmarkMark::Note => ("✏", theme.secondary_accent().into()),
            BookmarkMark::Auto => ("☆", theme.secondary_accent().into()),
            BookmarkMark::None => ("\u{2007}", theme.text_dim().into()), // figure space: a digit's advance
        }
    }
}

/// A dashed line above the first row of each piece of a stream with rotations, the piece's
/// file name on hover.
fn paint_piece_start(
    ui: &Ui,
    pieces: &[(usize, String)],
    line: usize,
    rect: egui::Rect,
    theme: &CyberTheme,
) {
    // The first piece starts the stream: no line above it.
    let Some((_, name)) = pieces.iter().skip(1).find(|(l, _)| *l == line) else {
        return;
    };
    let y = rect.top() + 0.5;
    let left = ui.max_rect().left();
    let right = ui.max_rect().right().max(rect.right());
    ui.painter().add(egui::Shape::dashed_line(
        &[egui::pos2(left, y), egui::pos2(right, y)],
        Stroke::new(1.0, theme.accent_color().gamma_multiply(0.7)),
        6.0,
        4.0,
    ));
    let strip = egui::Rect::from_min_max(egui::pos2(left, y - 2.0), egui::pos2(right, y + 2.0));
    if ui.rect_contains_pointer(strip) {
        egui::Tooltip::always_open(
            ui.ctx().clone(),
            ui.layer_id(),
            egui::Id::unique("piece_start").with(line),
            egui::PopupAnchor::Pointer,
        )
        .show(|ui| {
            ui.label(format!("↻ {name}"));
        });
    }
}

/// Tints the whole row of a search hit, drawing behind the widgets laid out in `row_rect`.
#[allow(clippy::too_many_arguments)]
fn paint_search_row_background(
    ui: &Ui,
    slot: egui::layers::ShapeIdx,
    row_rect: egui::Rect,
    theme: &CyberTheme,
    matches: bool,
    is_active: bool,
    selected: bool,
    bookmarked: bool,
    continues: bool,
) {
    let Some(fill) = row_tint(theme, matches, is_active, selected, bookmarked, continues) else {
        return;
    };
    let full = egui::Rect::from_min_max(
        egui::pos2(ui.max_rect().left(), row_rect.top()),
        egui::pos2(
            ui.max_rect().right().max(row_rect.right()),
            row_rect.bottom(),
        ),
    );
    ui.painter()
        .set(slot, egui::Shape::rect_filled(full, 0.0, fill));
}

/// The timeline histogram toggle of the filter row, and its search lane toggle while it
/// is shown. The time range itself is set from the stream bar's time span (`time_range`).
fn render_timeline_toggles(
    ui: &mut Ui,
    engine: &mut TailEngine,
    theme: &CyberTheme,
    lang: Language,
    search_view: &mut SearchViewPrefs,
) {
    let accent = theme.accent_color();
    if toggle_button(ui, theme, "📊", engine.timeline_open, accent.into())
        .on_hover_text(t(lang, "timeline_tip"))
        .clicked()
    {
        engine.timeline_open = !engine.timeline_open;
        engine.timeline_dirty = true;
    }
    if engine.timeline_open
        && toggle_button(
            ui,
            theme,
            "🔍",
            search_view.timeline_search_lane,
            accent.into(),
        )
        .on_hover_text(t(lang, "timeline_search_lane_tip"))
        .clicked()
    {
        search_view.timeline_search_lane = !search_view.timeline_search_lane;
    }
}

/// The timeline histogram above the rows (see `timeline_strip`): opening it times the
/// stream, in the background for a large file; a stream without usable timestamps gets
/// the no-timestamps hint instead. A click or drag becomes the time range, written into
/// the time range texts and applied like a typed one.
fn render_timeline(
    ui: &mut Ui,
    engine: &mut TailEngine,
    theme: &CyberTheme,
    lang: Language,
    search_view: &SearchViewPrefs,
) {
    engine.request_timeline();
    if engine.timestamps_complete() && !engine.timestamps_usable() {
        ui.label(
            RichText::new(format!("📊 ⓘ {}", t(lang, "time_range_unavailable")))
                .monospace()
                .size(10.5)
                .color(theme.text_dim()),
        )
        .on_hover_text(t(lang, "time_range_unavailable_tip"));
        return;
    }
    if let Some((from, to)) =
        crate::ui::timeline_strip::show(ui, engine, theme, lang, search_view.timeline_search_lane)
    {
        let (from_ok, to_ok) = engine.apply_time_range_text(&from, &to);
        engine.time_range_error = !from_ok || !to_ok;
        ui.ctx().request_repaint();
    }
    render_plot_legend(ui, engine, theme, lang);
    // "Explain this bar" / "Explain the time window" from the strip's menu.
    let ask = crate::ui::timeline_strip::explain_id(engine);
    if let Some(span) = ui.data_mut(|d| d.remove_temp::<(i64, i64)>(ask)) {
        engine.explain_request = Some(span);
    }
}

/// Toolbar toggle (Follow, Monitor, line numbers, Wrap, TXT/HEX/MD): an active one gets
/// a tinted fill and an accent border on top of the coloured label. On the light theme
/// the label colour alone was too close to the inactive grey to read as "on".
fn toggle_button(
    ui: &mut Ui,
    theme: &CyberTheme,
    label: &str,
    active: bool,
    accent: Color32,
) -> egui::Response {
    let text = if active {
        RichText::new(label).color(accent).monospace().strong()
    } else {
        RichText::new(label).color(theme.text_dim()).monospace()
    };
    let mut button = egui::Button::new(text);
    if active {
        button = button
            .fill(accent.gamma_multiply(0.20))
            .stroke(Stroke::new(1.0, accent.gamma_multiply(0.85)));
    }
    ui.add(button)
}

/// Toolbar selector of the stream's ANSI mode: `ANSI: auto → render` shows what auto
/// resolved to; picking a mode applies it at once (filters and search run again).
fn render_ansi_mode_selector(ui: &mut Ui, engine: &mut TailEngine, lang: Language) {
    use crate::ansi::AnsiMode;
    let mode_name = |mode: AnsiMode| match mode {
        AnsiMode::Auto => t(lang, "ansi_auto"),
        AnsiMode::Render => t(lang, "ansi_render"),
        AnsiMode::Strip => t(lang, "ansi_strip"),
        AnsiMode::Raw => t(lang, "ansi_raw"),
    };
    let selected = match engine.ansi_mode {
        AnsiMode::Auto => format!(
            "ANSI: {} → {}",
            mode_name(AnsiMode::Auto),
            mode_name(engine.ansi_effective())
        ),
        mode => format!("ANSI: {}", mode_name(mode)),
    };
    let mut current = engine.ansi_mode;
    egui::ComboBox::from_id_salt(format!("ansi_sel_{}", engine.path.display()))
        .selected_text(RichText::new(selected).monospace().size(11.0))
        .show_ui(ui, |ui| {
            for mode in AnsiMode::ALL {
                if ui
                    .selectable_value(&mut current, mode, mode_name(mode))
                    .clicked()
                {
                    engine.set_ansi_mode(mode);
                    ui.ctx().request_repaint();
                }
            }
        })
        .response
        .on_hover_text(t(lang, "tip_ansi"));
}

/// Glyph and name of a field parser choice, as the stream bar chip shows it.
fn field_choice_label(choice: &crate::fields::ParserChoice, lang: Language) -> String {
    use crate::fields::ParserChoice as P;
    match choice {
        P::Auto => format!("ƒ {}", t(lang, "ansi_auto")),
        P::Off => format!("ƒ {}", t(lang, "collapse_off")),
        P::Json => "{} JSON".to_string(),
        P::Logfmt => "k=v logfmt".to_string(),
        P::Apache => "(?) Apache".to_string(),
        P::Syslog => "(?) syslog".to_string(),
        P::Regex(_) => format!("(?) {}", t(lang, "fields_regex")),
        P::Format(name) => format!("◇ {name}"),
        P::Delimited { sep, .. } => format!(
            "▦ CSV {}",
            match *sep {
                b'\t' => t(lang, "fields_csv_tab").to_string(),
                other => (other as char).to_string(),
            }
        ),
    }
}

/// Stream bar chip of the field parser (Text view): `{} JSON`, `k=v logfmt`, `(?)` for
/// the regex parsers, `ƒ —` dimmed when auto found nothing. The menu forces a parser,
/// a regular expression with named groups (red while it is invalid), or off.
fn render_fields_selector(
    ui: &mut Ui,
    engine: &mut TailEngine,
    theme: &CyberTheme,
    lang: Language,
) {
    use crate::fields::ParserChoice as P;
    let choice = engine.field_choice().clone();
    let label = match (&choice, engine.field_auto()) {
        (P::Auto, Some(found)) => field_choice_label(found, lang),
        (P::Auto, None) => "ƒ —".to_string(),
        (other, _) => field_choice_label(other, lang),
    };
    let color = if engine.field_error().is_some() {
        theme.error_color()
    } else if engine.field_parser().is_some() {
        theme.accent_color()
    } else {
        theme.text_dim()
    };
    // The pattern being edited, with the active pattern it started from: when the active
    // one changes elsewhere (a session restored, a stream reopened) the edit starts over.
    let active = match &choice {
        P::Regex(p) => p.clone(),
        _ => String::new(),
    };
    let edit_id = egui::Id::unique("fields_regex_edit").with(&engine.path);
    let mut pattern: String = ui
        .ctx()
        .data(|d| d.get_temp::<(String, String)>(edit_id))
        .filter(|(from, _)| *from == active)
        .map(|(_, text)| text)
        .unwrap_or_else(|| active.clone());
    let mut picked: Option<P> = None;
    // Clicks inside keep the menu open, so the pattern field can take the focus.
    let config = egui::containers::menu::MenuConfig::new()
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside);
    let (menu, _) = egui::containers::menu::MenuButton::new(
        RichText::new(label).monospace().size(11.0).color(color),
    )
    .config(config)
    .ui(ui, |ui| {
        ui.set_min_width(260.0);
        let auto = match engine.field_auto() {
            Some(found) => format!(
                "{} → {}",
                field_choice_label(&P::Auto, lang),
                field_choice_label(found, lang)
            ),
            None => format!(
                "{} → {}",
                field_choice_label(&P::Auto, lang),
                t(lang, "fields_none")
            ),
        };
        let items = [
            (P::Auto, auto),
            (P::Json, field_choice_label(&P::Json, lang)),
            (P::Logfmt, field_choice_label(&P::Logfmt, lang)),
            (P::Apache, field_choice_label(&P::Apache, lang)),
            (P::Syslog, field_choice_label(&P::Syslog, lang)),
            (P::Off, field_choice_label(&P::Off, lang)),
        ];
        for (item, text) in items {
            if ui
                .selectable_label(choice == item, RichText::new(text).monospace())
                .clicked()
            {
                picked = Some(item);
                ui.close();
            }
        }
        // The user's log formats (the `formats` folder next to `fasttail.ini`).
        let library = crate::log_format::library();
        let formats: Vec<_> = library.formats.iter().filter(|f| !f.builtin).collect();
        if !formats.is_empty() {
            ui.separator();
            for format in formats {
                let item = P::Format(format.name().to_string());
                let text = field_choice_label(&item, lang);
                let on = matches!(&choice, P::Format(n) if n.eq_ignore_ascii_case(format.name()));
                let mut row = ui.selectable_label(on, RichText::new(text).monospace());
                if let Some(file) = &format.file {
                    row = row.on_hover_text(file.display().to_string());
                }
                if row.clicked() {
                    picked = Some(item);
                    ui.close();
                }
            }
        }
        // CSV / TSV: the separator, and whether the first row names the columns.
        ui.separator();
        let current = match (&choice, engine.field_auto()) {
            (P::Delimited { sep, header }, _) => Some((*sep, *header)),
            (P::Auto, Some(P::Delimited { sep, header })) => Some((*sep, *header)),
            _ => None,
        };
        ui.horizontal(|ui| {
            ui.label(RichText::new(t(lang, "fields_csv")).monospace());
            for sep in crate::fields::SEPARATORS {
                let text = match sep {
                    b'\t' => t(lang, "fields_csv_tab").to_string(),
                    other => (other as char).to_string(),
                };
                let on = matches!(choice, P::Delimited { sep: s, .. } if s == sep);
                if ui
                    .selectable_label(on, RichText::new(text).monospace())
                    .on_hover_text(t(lang, "fields_csv_sep_tip"))
                    .clicked()
                {
                    let header = current.is_none_or(|(_, h)| h);
                    picked = Some(P::Delimited { sep, header });
                    ui.close();
                }
            }
        });
        if let Some((sep, header)) = current {
            let mut on = header;
            if ui.checkbox(&mut on, t(lang, "fields_csv_header")).clicked() {
                picked = Some(P::Delimited { sep, header: on });
            }
        }
        ui.separator();
        let is_regex = matches!(choice, P::Regex(_));
        ui.label(
            RichText::new(field_choice_label(&P::Regex(String::new()), lang))
                .monospace()
                .color(if is_regex {
                    theme.accent_color()
                } else {
                    theme.text_primary()
                }),
        );
        let invalid = is_regex && engine.field_error().is_some();
        let mut edit = egui::TextEdit::singleline(&mut pattern)
            .font(egui::TextStyle::Monospace)
            .hint_text(t(lang, "fields_regex_hint"))
            .desired_width(f32::INFINITY);
        if invalid {
            edit = edit.text_color(theme.error_color().into());
        }
        let response = ui.add(edit);
        if let Some(error) = engine.field_error().filter(|_| is_regex) {
            ui.label(
                RichText::new(format!("{}: {error}", t(lang, "fields_regex_invalid")))
                    .small()
                    .color(theme.error_color()),
            );
        }
        let enter = response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        if enter || ui.button(t(lang, "fields_regex_apply")).clicked() {
            picked = Some(P::Regex(pattern.clone()));
            ui.close();
        }
    });
    let mut tip = t(lang, "tip_fields").to_string();
    match (&choice, engine.field_error()) {
        (P::Format(name), Some(_)) => {
            tip = format!(
                "{tip}\n{}",
                t(lang, "fields_format_missing").replace("{0}", name)
            );
        }
        (_, Some(error)) => {
            tip = format!("{tip}\n{}: {error}", t(lang, "fields_regex_invalid"));
        }
        _ => {}
    }
    menu.on_hover_text(tip);
    ui.ctx()
        .data_mut(|d| d.insert_temp(edit_id, (active, pattern)));
    if let Some(choice) = picked {
        engine.set_field_choice(choice);
        ui.ctx().request_repaint();
    }
}

/// Toolbar selector of the stream's collapse of repeated lines (also cycled with
/// CTRL + SHIFT + D): picking a mode detects the groups again.
fn render_collapse_selector(ui: &mut Ui, engine: &mut TailEngine, lang: Language) {
    use crate::collapse::CollapseMode;
    let mode_name = |mode: CollapseMode| match mode {
        CollapseMode::Off => t(lang, "collapse_off"),
        CollapseMode::Exact => t(lang, "collapse_exact"),
        CollapseMode::Numbers => t(lang, "collapse_numbers"),
    };
    let mut current = engine.collapse_mode();
    let selected = format!("× {}: {}", t(lang, "collapse_label"), mode_name(current));
    egui::ComboBox::from_id_salt(format!("collapse_sel_{}", engine.path.display()))
        .selected_text(RichText::new(selected).monospace().size(11.0))
        .show_ui(ui, |ui| {
            for mode in CollapseMode::ALL {
                if ui
                    .selectable_value(&mut current, mode, mode_name(mode))
                    .clicked()
                {
                    engine.set_collapse_mode(mode);
                    ui.ctx().request_repaint();
                }
            }
        })
        .response
        .on_hover_text(t(lang, "tip_collapse"));
}

/// Stream bar `±N` drag value: lines of context shown around each filter match (0 to
/// `MAX_CONTEXT_LINES`, per stream). Drawn dimmed while the stream has no active filter,
/// when it has no effect.
/// A drag applies once, when it ends: each step would otherwise rebuild the ranges (a
/// worker per step on a huge filter), so the value being dragged is kept in egui memory.
fn render_context_lines_control(ui: &mut Ui, engine: &mut TailEngine, lang: Language) {
    let drag_id = egui::Id::unique("context_lines_drag").with(&engine.path);
    let mut n = ui
        .data(|d| d.get_temp::<u8>(drag_id))
        .unwrap_or_else(|| engine.context_lines());
    ui.scope(|ui| {
        if !engine.is_filter_active() {
            ui.multiply_opacity(0.45);
        }
        let response = ui
            .add(
                egui::DragValue::new(&mut n)
                    .range(0..=crate::context_lines::MAX_CONTEXT_LINES)
                    .speed(0.2)
                    .prefix("± "),
            )
            .on_hover_text(t(lang, "context_lines_tip"));
        if response.dragged() {
            ui.data_mut(|d| d.insert_temp(drag_id, n));
        } else {
            ui.data_mut(|d| d.remove::<u8>(drag_id));
            if n != engine.context_lines() {
                engine.set_context_lines(n);
                ui.ctx().request_repaint();
            }
        }
    });
}

/// Stream bar part of a compressed stream: `decompressing N%` with a cancel button while
/// the job runs, then why the content is partial if it stopped early, and a button that
/// extracts the archive again.
fn render_compressed_status(
    ui: &mut Ui,
    engine: &mut TailEngine,
    theme: &CyberTheme,
    lang: Language,
) {
    use crate::compressed::{JobState, StopReason};
    let Some(c) = engine.compressed.as_ref() else {
        return;
    };
    ui.separator();
    let mut tip = c.archive.display().to_string();
    if let Some(entry) = &c.entry {
        tip.push_str(&format!("\n› {entry}"));
    }
    let state = c.state();
    let mut cancel = false;
    let mut reload = false;
    match &state {
        JobState::Running => {
            ui.label(
                RichText::new(format!(
                    "🗜 {} {:.0}%",
                    t(lang, "compressed_decompressing"),
                    c.progress() * 100.0
                ))
                .monospace()
                .color(theme.warn_color()),
            )
            .on_hover_text(tip);
            cancel = ui
                .button(RichText::new("✖").monospace())
                .on_hover_text(t(lang, "compressed_cancel"))
                .clicked();
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(100));
        }
        JobState::Done => {
            ui.label(
                RichText::new("🗜")
                    .monospace()
                    .color(theme.secondary_accent()),
            )
            .on_hover_text(tip);
        }
        JobState::Stopped(reason) => {
            let why = match reason {
                StopReason::Cancelled => t(lang, "compressed_cancelled").to_string(),
                StopReason::CapReached(cap) => t(lang, "compressed_cap_reached")
                    .replace("{size}", &crate::ui::zip_picker::human_size(*cap)),
                StopReason::DiskFull { volume } => {
                    t(lang, "compressed_disk_full").replace("{volume}", volume)
                }
                StopReason::Tar => t(lang, "compressed_tar").to_string(),
                StopReason::NoSuchEntry => t(lang, "compressed_no_such_entry").to_string(),
                StopReason::Refused(refusal) => crate::ui::zip_picker::refusal_text(lang, refusal),
                StopReason::WindowTooLarge => t(lang, "compressed_window_too_large").to_string(),
                StopReason::Failed(err) => format!("{}: {err}", t(lang, "compressed_failed")),
            };
            // Nothing was written for a refused tar: the content is not "partial".
            let text = if matches!(reason, StopReason::Tar) || c.written() == 0 {
                format!("🗜 {why}")
            } else {
                format!("🗜 {} ({why})", t(lang, "compressed_partial"))
            };
            ui.label(RichText::new(text).monospace().color(theme.warn_color()))
                .on_hover_text(tip);
        }
    }
    if !matches!(state, JobState::Running)
        && ui
            .button(RichText::new("⟳").monospace())
            .on_hover_text(t(lang, "compressed_reload"))
            .clicked()
    {
        reload = true;
    }
    if cancel {
        c.cancel();
    }
    if reload {
        if let Err(err) = engine.reload_compressed() {
            engine.view_notice = Some(format!("{}: {err}", t(lang, "compressed_failed")));
        }
        ui.ctx().request_repaint();
    }
}

/// Stream bar part of a listener: where it listens, the connections and the lines
/// dropped, and a warning when other machines can reach it.
fn render_listener_status(ui: &mut Ui, engine: &TailEngine, theme: &CyberTheme, lang: Language) {
    let Some(l) = engine.listener.as_ref() else {
        return;
    };
    ui.separator();
    let at = l
        .bound
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    let mut text = t(lang, "listen_status")
        .replace("{0}", &at)
        .replace("{1}", &l.connections().to_string())
        .replace("{2}", &l.dropped().to_string());
    text.push_str(" · ");
    text.push_str(&t(lang, "listen_rate").replace("{0}", &l.lines_per_sec().to_string()));
    if l.refused() > 0 {
        text.push_str(" · ");
        text.push_str(&t(lang, "listen_refused").replace("{0}", &l.refused().to_string()));
    }
    let color = if l.dropped() > 0 {
        theme.warn_color()
    } else {
        theme.text_dim()
    };
    ui.label(RichText::new(format!("📡 {text}")).monospace().color(color))
        .on_hover_text(l.spec.to_uri());
    if l.spec.is_exposed() {
        ui.label(
            RichText::new(format!("⚠ {}", t(lang, "listen_exposed")))
                .monospace()
                .color(theme.warn_color()),
        );
    }
    ui.ctx()
        .request_repaint_after(std::time::Duration::from_secs(1));
}

/// Stream bar part of an Event Log stream: reading the history, following (with the
/// events read), resubscribing, or the error that stopped it.
fn render_eventlog_status(ui: &mut Ui, engine: &TailEngine, theme: &CyberTheme, lang: Language) {
    let Some(e) = engine.event_log.as_ref() else {
        return;
    };
    use crate::eventlog::State;
    ui.separator();
    let n = crate::ui::dock::group_thousands(e.events() as usize);
    let (key, warn) = match e.state() {
        State::History => ("eventlog_state_history", false),
        State::Live => ("eventlog_state_live", false),
        State::Resubscribing => ("eventlog_state_resubscribing", true),
        State::Done => ("eventlog_state_done", false),
        State::Failed => ("eventlog_state_failed", true),
    };
    let mut text = t(lang, key).replace("{0}", &n);
    if let Some(err) = e.error() {
        text.push_str(&format!(": {err}"));
    }
    let color = if warn {
        theme.warn_color()
    } else {
        theme.text_dim()
    };
    ui.label(RichText::new(format!("🗒 {text}")).monospace().color(color))
        .on_hover_text(e.spec.to_path().display().to_string());
    ui.ctx()
        .request_repaint_after(std::time::Duration::from_secs(1));
}

/// Stream bar part of a debug-output capture: messages received and dropped, the
/// filter in the tooltip.
fn render_debug_status(ui: &mut Ui, engine: &TailEngine, theme: &CyberTheme, lang: Language) {
    let Some(d) = engine.debug_output.as_ref() else {
        return;
    };
    ui.separator();
    let text = t(lang, "dbwin_status")
        .replace("{0}", &d.received().to_string())
        .replace("{1}", &d.dropped().to_string());
    let color = if d.dropped() > 0 {
        theme.warn_color()
    } else {
        theme.text_dim()
    };
    ui.label(RichText::new(format!("🪲 {text}")).monospace().color(color))
        .on_hover_text(d.spec.to_uri());
    ui.ctx()
        .request_repaint_after(std::time::Duration::from_secs(1));
}

/// Stream bar part of a remote file: its connection state (the client's messages in the
/// tooltip), and Disconnect or Reconnect.
fn render_ssh_status(ui: &mut Ui, engine: &mut TailEngine, theme: &CyberTheme, lang: Language) {
    let Some(s) = engine.ssh.as_mut() else {
        return;
    };
    ui.separator();
    let state = s.state();
    let (text, warn) = crate::ssh_source::state_text(&state, lang);
    let icon = match state {
        crate::ssh_source::SshState::Following => "●",
        crate::ssh_source::SshState::Disconnected(_) => "⏹",
        _ => "⏳",
    };
    let color = if warn {
        theme.warn_color()
    } else {
        theme.text_dim()
    };
    let label = ui.label(
        RichText::new(format!("{icon} {text}"))
            .monospace()
            .color(color),
    );
    let messages = s.messages();
    let tip = if messages.trim().is_empty() {
        s.spec.to_uri()
    } else {
        format!("{}\n\n{}", s.spec.to_uri(), messages.trim_end())
    };
    label.on_hover_text(tip);
    if let Some(name) = s.switched() {
        ui.label(
            RichText::new(format!(
                "ⓘ {}",
                t(lang, "ssh_switched").replace("{0}", &name)
            ))
            .monospace()
            .color(theme.text_dim()),
        );
    }
    if s.is_stopped() {
        if ui
            .button(format!("⟳ {}", t(lang, "system_reconnect")))
            .on_hover_text(t(lang, "ssh_reconnect_tip"))
            .clicked()
        {
            s.reconnect_requested = true;
        }
    } else if ui
        .button(t(lang, "ssh_disconnect"))
        .on_hover_text(t(lang, "ssh_disconnect_tip"))
        .clicked()
    {
        s.disconnect_requested = true;
    }
    if !matches!(state, crate::ssh_source::SshState::Following) {
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(500));
    }
}

/// Stream bar part of rotations: the offer to include a file's rotations, or for a stream
/// with them their count and Go to piece.
/// The Append button of a clipboard stream: the next paste goes at its end.
fn render_clipboard_status(
    ui: &mut Ui,
    engine: &mut TailEngine,
    theme: &CyberTheme,
    lang: Language,
) {
    let Some(c) = engine.clipboard.as_mut() else {
        return;
    };
    ui.separator();
    let busy = c.copier.is_reading();
    if ui
        .add_enabled(
            !busy,
            egui::Button::new(
                RichText::new(format!("📋 {}", t(lang, "clip_append")))
                    .monospace()
                    .color(theme.accent_color()),
            ),
        )
        .on_hover_text(t(lang, "clip_append_tip"))
        .on_disabled_hover_text(t(lang, "clip_busy"))
        .clicked()
    {
        c.append_requested = true;
        ui.ctx().request_repaint();
    }
}

fn render_rotation_status(
    ui: &mut Ui,
    engine: &mut TailEngine,
    theme: &CyberTheme,
    lang: Language,
) {
    if let Some((count, bytes)) = engine.rotation_offer {
        ui.separator();
        let text = t(lang, "rot_offer")
            .replace("{0}", &count.to_string())
            .replace("{1}", &crate::ui::zip_picker::human_size(bytes));
        if ui
            .button(
                RichText::new(format!("↻ {text}"))
                    .monospace()
                    .color(theme.accent_color()),
            )
            .on_hover_text(t(lang, "rot_offer_tip"))
            .clicked()
        {
            engine.rotation_request = true;
            engine.rotation_offer = None;
            ui.ctx().request_repaint();
        }
        if ui
            .small_button("✕")
            .on_hover_text(t(lang, "rot_dismiss_tip"))
            .clicked()
        {
            engine.rotation_offer = None;
        }
        return;
    }
    if engine.rotation.is_none() {
        return;
    }
    let pieces = engine.rotation_pieces();
    ui.separator();
    let rotations = engine.rotation.as_ref().map_or(0, |r| r.pieces);
    let mut jump = None;
    ui.menu_button(
        RichText::new(format!(
            "↻ {}",
            t(lang, "rot_pieces").replace("{0}", &rotations.to_string())
        ))
        .monospace()
        .color(theme.text_dim()),
        |ui| {
            ui.label(RichText::new(t(lang, "rot_goto")).strong());
            for (line, name) in &pieces {
                if ui
                    .button(RichText::new(format!("{name}  #{}", line + 1)).monospace())
                    .clicked()
                {
                    jump = Some(*line);
                    ui.close();
                }
            }
        },
    );
    if let Some(line) = jump {
        let _ = engine.request_jump(line, lang);
    }
}

/// Stream bar part of a source plugin stream: running, restarting, ended (its standard
/// error in the tooltip, its last line shown) or why it does not run, and Start.
fn render_plugin_status(ui: &mut Ui, engine: &mut TailEngine, theme: &CyberTheme, lang: Language) {
    use crate::plugin_source::{Block, Status};
    let Some(s) = engine.plugin.as_mut() else {
        return;
    };
    ui.separator();
    let name = s.uri.name.clone();
    let status = s.status();
    let (icon, text) = match status {
        Status::Running => ("▶", t(lang, "plug_status_running").to_string()),
        Status::Restarting { attempt, .. } => (
            "⟳",
            t(lang, "plug_status_restarting").replace("{0}", &attempt.to_string()),
        ),
        Status::Ended(Some(code)) => (
            "⏹",
            t(lang, "plug_status_ended").replace("{0}", &code.to_string()),
        ),
        Status::Ended(None) => ("⏹", t(lang, "plug_status_ended_plain").to_string()),
        Status::Failed => (
            "⚠",
            t(lang, "plug_status_failed").replace("{0}", s.error.as_deref().unwrap_or("")),
        ),
        Status::Blocked(block) => {
            let key = match block {
                Block::Missing => "plug_status_missing",
                Block::NotEnabled => "plug_status_disabled",
                Block::Changed => "plug_status_changed",
                Block::NeedsValues => "plug_status_values",
            };
            ("⚠", t(lang, key).replace("{0}", &name))
        }
    };
    let color = if status == Status::Running {
        theme.text_dim()
    } else {
        theme.warn_color()
    };
    let label = ui.label(
        RichText::new(format!("🔌 {icon} {text}"))
            .monospace()
            .color(color),
    );
    let stderr = s.stderr_tail();
    let failed =
        matches!(status, Status::Ended(code) if code != Some(0)) || status == Status::Failed;
    if !stderr.trim().is_empty() {
        label.on_hover_text(stderr.trim_end());
        if failed {
            let last: String = stderr
                .trim_end()
                .lines()
                .last()
                .unwrap_or("")
                .chars()
                .take(120)
                .collect();
            ui.label(RichText::new(last).monospace().color(theme.warn_color()));
        }
    }
    match status {
        Status::Running => {}
        Status::Restarting { .. } => ui
            .ctx()
            .request_repaint_after(std::time::Duration::from_millis(500)),
        _ => {
            if ui
                .button(format!("▶ {}", t(lang, "plug_start")))
                .on_hover_text(t(lang, "plug_start_tip"))
                .clicked()
            {
                s.start_requested = true;
                ui.ctx().request_repaint();
            }
        }
    }
}

/// Stream bar part of a system source once its command ended: the exit code and the
/// last line it wrote, and Reconnect.
fn render_system_status(ui: &mut Ui, engine: &mut TailEngine, theme: &CyberTheme, lang: Language) {
    let Some((code, last)) = engine.system_end() else {
        return;
    };
    ui.separator();
    let ended = match code {
        Some(code) => t(lang, "system_ended").replace("{0}", &code.to_string()),
        None => t(lang, "system_ended_plain").to_string(),
    };
    let label = ui.label(
        RichText::new(format!("⏹ {ended}"))
            .monospace()
            .color(theme.warn_color()),
    );
    if !last.is_empty() {
        label.on_hover_text(last);
    }
    if ui
        .button(format!("⟳ {}", t(lang, "system_reconnect")))
        .on_hover_text(t(lang, "system_reconnect_tip"))
        .clicked()
    {
        if let Some(s) = engine.system.as_mut() {
            s.reconnect_requested = true;
        }
        ui.ctx().request_repaint();
    }
}

/// Stream bar part of the standard-input stream: nothing while input flows, then that
/// it ended (with the line count) or failed, and that earlier input was discarded when
/// the spool restarted at its limit.
fn render_stdin_status(ui: &mut Ui, engine: &TailEngine, theme: &CyberTheme, lang: Language) {
    use crate::stdin_source::{InputState, RestartReason};
    let Some(s) = engine.piped() else {
        return;
    };
    let tip = t(lang, "stdin_footer").replace("{path}", &s.spool_path().display().to_string());
    match s.state() {
        InputState::Reading => {}
        // A system source says it ended with its exit code (`render_system_status`).
        InputState::Ended
            if engine.system.is_some()
                || engine.ssh.is_some()
                || engine.listener.is_some()
                || engine.debug_output.is_some() => {}
        InputState::Ended => {
            ui.separator();
            ui.label(
                RichText::new(format!(
                    "⏹ {}",
                    t(lang, "stdin_ended").replace("{lines}", &engine.total_lines().to_string())
                ))
                .monospace()
                .color(theme.secondary_accent()),
            )
            .on_hover_text(tip.clone());
        }
        InputState::Failed(err) => {
            ui.separator();
            ui.label(
                RichText::new(format!(
                    "⚠ {}",
                    t(lang, "stdin_failed").replace("{error}", &err)
                ))
                .monospace()
                .color(theme.warn_color()),
            )
            .on_hover_text(tip.clone());
        }
    }
    if let Some(reason) = s.restart_reason() {
        let text = match reason {
            RestartReason::CapReached(cap) => t(lang, "stdin_restarted_cap")
                .replace("{size}", &crate::ui::zip_picker::human_size(cap)),
            RestartReason::Replaced => t(lang, "ssh_replaced").to_string(),
            RestartReason::LowDisk { volume } => {
                t(lang, "stdin_restarted_disk").replace("{volume}", &volume)
            }
        };
        ui.separator();
        ui.label(
            RichText::new(format!("ⓘ {text}"))
                .monospace()
                .color(theme.warn_color()),
        )
        .on_hover_text(tip);
    }
}

/// Translation key naming a background scan, as shown in the stream bar.
fn scan_kind_key(kind: crate::scan_job::ScanKind) -> &'static str {
    match kind {
        crate::scan_job::ScanKind::Index => "scan_indexing",
        crate::scan_job::ScanKind::Filter => "scan_filtering",
        crate::scan_job::ScanKind::Search => "scan_searching",
        crate::scan_job::ScanKind::Levels => "scan_levels",
        crate::scan_job::ScanKind::Timestamps => "scan_timestamps",
        crate::scan_job::ScanKind::AutoBookmarks => "scan_auto_bookmarks",
        crate::scan_job::ScanKind::Collapse => "scan_collapsing",
        crate::scan_job::ScanKind::FieldStats => "scan_statistics",
        crate::scan_job::ScanKind::Query => "scan_query",
        crate::scan_job::ScanKind::Patterns => "scan_patterns",
        crate::scan_job::ScanKind::Explain => "scan_explain",
        crate::scan_job::ScanKind::Plot => "scan_plot",
        crate::scan_job::ScanKind::Operations => "scan_operations",
    }
}

#[allow(clippy::too_many_arguments)]
fn render_log_stream(
    ui: &mut Ui,
    engine: &mut TailEngine,
    theme: &CyberTheme,
    lang: Language,
    search_query: &mut String,
    search_history: &mut Vec<String>,
    sound_enabled: bool,
    font_size: f32,
    level_colors: bool,
    new_size_unit: &mut Option<crate::tail_engine::SizeUnit>,
    is_focused: bool,
    quick_labels: &mut Vec<QuickLabel>,
    labels_changed: &mut bool,
    external_tools: &[ExternalTool],
    tool_runner: &mut ToolRunner,
    search_view: &mut SearchViewPrefs,
    time_delta_gap_ms: u64,
    filter_presets: &mut Vec<FilterPreset>,
    preset_events: &mut PresetEvents,
    palette_action: Option<ActionId>,
    markdown_caches: &mut MarkdownCaches,
) {
    // A command palette action runs through the same code as its button, menu item or
    // key, so both have exactly the same effect.
    let act = |id: ActionId| palette_action == Some(id);
    let font_id = egui::FontId::monospace(font_size);
    let hex_row_height = ui.ctx().fonts_mut(|f| f.row_height(&font_id));
    let row_height = (hex_row_height * 1.25).max(18.0).ceil();
    let viewport_height = ui.available_height().max(200.0);
    let bytes_per_row = engine.hex_columns.max(8);

    // Synchronize search matches with the current query, debounced while the user is typing
    match engine.search_edited_at {
        Some(edited) if edited.elapsed() < SEARCH_DEBOUNCE => {
            ui.ctx()
                .request_repaint_after(SEARCH_DEBOUNCE - edited.elapsed());
        }
        _ => {
            engine.search_edited_at = None;
            engine.update_search(search_query);
        }
    }
    // The results pane shows while a query is active; the rows get what it leaves, so
    // centring a target measures against that.
    let pane_visible = search_view.search_pane && !engine.last_searched_query.is_empty();
    let viewport_height = if pane_visible {
        (viewport_height - search_view.search_pane_height).max(MIN_ROWS_HEIGHT)
    } else {
        viewport_height
    };
    let viewport_height = if engine.timeline_open {
        (viewport_height - crate::ui::timeline_strip::STRIP_HEIGHT).max(MIN_ROWS_HEIGHT)
    } else {
        viewport_height
    };

    // Viewport movement helpers. Extend mode maps lines to pixels through the constant row
    // height; wrap mode hands the wrap renderer a request that it resolves through the real
    // row heights (see `wrap_layout`), so every jump stays anchored to a line index.
    engine.sync_row_mode(row_height);
    let wrap_view = |engine: &TailEngine| engine.wraps_rows() && !engine.view_mode.is_bytes();
    let top_row = |engine: &TailEngine| -> usize {
        if wrap_view(engine) {
            engine.wrap_anchor.row
        } else {
            (engine.current_scroll_y / row_height).round() as usize
        }
    };
    let scroll_lines = |engine: &mut TailEngine, n: i64| {
        engine.follow_tail = false;
        if wrap_view(engine) {
            engine.wrap_request = Some(WrapScroll::Lines(n));
        } else {
            engine.requested_scroll_y =
                Some((engine.current_scroll_y + n as f32 * row_height).max(0.0));
        }
    };
    let scroll_pages = |engine: &mut TailEngine, n: i32| {
        engine.follow_tail = false;
        if wrap_view(engine) {
            engine.wrap_request = Some(WrapScroll::Pages(n));
        } else {
            let visible_lines = ((viewport_height / row_height).floor() as usize).max(1);
            let current_line = (engine.current_scroll_y / row_height).round() as usize;
            let target_line = if n < 0 {
                current_line.saturating_sub(visible_lines * n.unsigned_abs() as usize)
            } else {
                current_line + visible_lines * n as usize
            };
            engine.requested_scroll_y = Some(target_line as f32 * row_height);
        }
    };
    let scroll_top = |engine: &mut TailEngine| {
        engine.follow_tail = false;
        if wrap_view(engine) {
            engine.wrap_request = Some(WrapScroll::Top);
        } else {
            engine.requested_scroll_y = Some(0.0);
        }
    };
    let scroll_bottom = |engine: &mut TailEngine| {
        engine.follow_tail = !engine.is_compressed();
        if wrap_view(engine) {
            engine.wrap_request = Some(WrapScroll::Bottom);
        } else {
            let max_y = (engine.visible_line_count() as f32 * row_height).max(0.0);
            engine.requested_scroll_y = Some(max_y);
        }
    };
    // Scroll to a search target (a line index, or a byte offset in HEX view), centering it
    // in the viewport
    let scroll_to_target = |engine: &mut TailEngine, target: usize| {
        if engine.view_mode == crate::tail_engine::ViewMode::Asm {
            // The row holding the target starts the screen (see `render_asm_stream`).
            engine.scroll_to_byte = Some(target);
            engine.follow_tail = false;
        } else if engine.view_mode == crate::tail_engine::ViewMode::Hex {
            let row_y = (target / bytes_per_row) as f32 * hex_row_height;
            engine.requested_scroll_y = Some((row_y - viewport_height / 2.0).max(0.0));
            engine.requested_scroll_x = Some(0.0);
            engine.follow_tail = false;
        } else if wrap_view(engine) {
            engine.scroll_to_line = None;
            engine.wrap_request = Some(WrapScroll::CenterLine(target));
            engine.follow_tail = false;
        } else {
            engine.scroll_to_line = Some(target);
            if let Some(row_y) = engine
                .get_visible_row_of_line(target)
                .map(|v_row| v_row as f32 * row_height)
            {
                engine.requested_scroll_y = Some((row_y - viewport_height / 2.0).max(0.0));
                engine.requested_scroll_x = Some(0.0);
                engine.follow_tail = false;
            }
        }
    };

    // F4 / SHIFT + F4 walk to the next line of a rule, at most `RULE_SEEK_BUDGET` per
    // frame; a match is shown through `request_jump`, handled right below.
    let sought = engine.rule_seek_pattern().map(str::to_owned);
    match engine.step_rule_seek(crate::tail_engine::RULE_SEEK_BUDGET, lang) {
        Some(crate::tail_engine::RuleSeekStep::Found { wrapped, .. })
            if wrapped && sound_enabled =>
        {
            crate::audio::SoundAlertPreset::Beep.play();
        }
        Some(crate::tail_engine::RuleSeekStep::Found { .. }) => {}
        Some(crate::tail_engine::RuleSeekStep::Pending) => ui.ctx().request_repaint(),
        Some(crate::tail_engine::RuleSeekStep::NotFound) => {
            engine.view_notice =
                Some(t(lang, "rule_nav_none").replace("{rule}", sought.as_deref().unwrap_or("")));
        }
        None => {}
    }

    // A reload cleared the lines hidden by hand: said once.
    if engine.hidden_cleared {
        engine.hidden_cleared = false;
        engine.view_notice = Some(t(lang, "hidden_cleared").to_string());
    }
    // A result of the search across streams asked for this line (`request_jump`).
    if let Some(line) = engine.pending_jump.take() {
        let target = if engine.view_mode.is_bytes() {
            engine.line_offsets.get(line).map(|&off| off as usize)
        } else {
            Some(line)
        };
        if let Some(target) = target {
            scroll_to_target(engine, target);
            ui.ctx().request_repaint();
        }
    }

    // F3 and Shift+F3 shortcuts: only the stream in the focused dock leaf reacts
    let f3_pressed = is_focused && ui.input(|i| i.key_pressed(egui::Key::F3));
    let shift_f3 = (f3_pressed && ui.input(|i| i.modifiers.shift)) || act(ActionId::SearchPrev);
    let next_f3 = (f3_pressed && !ui.input(|i| i.modifiers.shift)) || act(ActionId::SearchNext);

    // With the box empty, F3 walks the kept searches (the focused one, else all).
    let walk_named = search_query.trim().is_empty() && !engine.named.is_empty();
    if walk_named && (next_f3 || shift_f3) {
        let from = engine
            .selection_anchor
            .or_else(|| {
                engine
                    .current_row()
                    .and_then(|r| engine.get_actual_line_idx(r))
            })
            .unwrap_or(0);
        if engine.next_named(from, next_f3).is_some() {
            if let Some(line) = engine.scroll_to_line {
                engine.select_row(line);
            }
            ui.ctx().request_repaint();
        }
    } else if next_f3 {
        if let Some(target) = engine.search_next(sound_enabled) {
            scroll_to_target(engine, target);
            push_search_history(search_history, search_query);
            ui.ctx().request_repaint();
        }
    } else if shift_f3 {
        if let Some(target) = engine.search_prev(sound_enabled) {
            scroll_to_target(engine, target);
            push_search_history(search_history, search_query);
            ui.ctx().request_repaint();
        }
    }

    // Stream status bar
    ui.horizontal(|ui| {
        let check =
            |on: bool, key: &str| format!("{} {}", if on { "☑" } else { "☐" }, t(lang, key));
        let follow_label = check(
            engine.follow_tail && !engine.is_compressed(),
            "follow_label",
        );
        if engine.is_compressed() {
            // A compressed stream is a static snapshot of the archive: nothing to follow.
            ui.add_enabled_ui(false, |ui| {
                toggle_button(ui, theme, &follow_label, false, theme.accent_color().into())
            })
            .inner
            .on_disabled_hover_text(t(lang, "compressed_follow_tip"));
        } else if toggle_button(
            ui,
            theme,
            &follow_label,
            engine.follow_tail,
            theme.accent_color().into(),
        )
        .on_hover_text(t(lang, "tip_follow_tail"))
        .clicked()
            || act(ActionId::Follow)
        {
            engine.follow_tail = !engine.follow_tail;
            ui.ctx().request_repaint();
        }

        ui.separator();

        // Auto-update: reads the lines appended to the file (internally "monitor").
        let monitor_label = check(engine.is_watching, "auto_update");
        if toggle_button(
            ui,
            theme,
            &monitor_label,
            engine.is_watching,
            theme.accent_color().into(),
        )
        .on_hover_text(t(lang, "tip_monitor"))
        .clicked()
            || act(ActionId::Monitor)
        {
            engine.is_watching = !engine.is_watching;
            ui.ctx().request_repaint();
        }

        ui.separator();

        // View mode: one drop-down listing the modes the stream can use now (MD only
        // within the Markdown limit), in a fixed place before the controls that come and
        // go with the mode. The palette and key actions stay as they were.
        use crate::tail_engine::ViewMode;
        let current_mode = match engine.view_mode {
            ViewMode::Filtered => ViewMode::Text,
            mode => mode,
        };
        let md_too_large = engine.markdown_too_large();
        let md_limit_mb = (engine.markdown_max_bytes / (1024 * 1024)).max(1);
        let md_msg = t(lang, "md_too_large").replace("{limit}", &md_limit_mb.to_string());
        let mode_entry = |mode: ViewMode| -> (&'static str, egui::Color32, &str) {
            match mode {
                ViewMode::Hex => (
                    "🔢 HEX",
                    theme.secondary_accent().into(),
                    t(lang, "tip_mode_hex"),
                ),
                ViewMode::Asm => (
                    "⚙ ASM",
                    theme.secondary_accent().into(),
                    t(lang, "tip_mode_asm"),
                ),
                ViewMode::Markdown => ("📝 MD", theme.warn_color().into(), t(lang, "tip_mode_md")),
                _ => (
                    "🔤 TXT",
                    theme.accent_color().into(),
                    t(lang, "tip_mode_txt"),
                ),
            }
        };
        let (label, colour, tip) = mode_entry(current_mode);
        let mut chosen: Option<ViewMode> = None;
        egui::ComboBox::from_id_salt(egui::Id::unique("view_mode").with(&engine.path))
            .selected_text(RichText::new(label).monospace().strong().color(colour))
            .width(84.0)
            .show_ui(ui, |ui| {
                let mut modes = vec![ViewMode::Text, ViewMode::Hex, ViewMode::Asm];
                if !md_too_large {
                    modes.push(ViewMode::Markdown);
                }
                for mode in modes {
                    let (label, colour, tip) = mode_entry(mode);
                    if ui
                        .selectable_label(
                            current_mode == mode,
                            RichText::new(label).monospace().color(colour),
                        )
                        .on_hover_text(tip)
                        .clicked()
                    {
                        chosen = Some(mode);
                    }
                }
                if md_too_large {
                    ui.separator();
                    ui.add_enabled(
                        false,
                        egui::Label::new(RichText::new(format!("📝 MD: {md_msg}")).small()),
                    );
                }
            })
            .response
            .on_hover_text(tip);
        for (action, mode) in [
            (ActionId::ViewText, ViewMode::Text),
            (ActionId::ViewHex, ViewMode::Hex),
            (ActionId::ViewAsm, ViewMode::Asm),
            (ActionId::ViewMarkdown, ViewMode::Markdown),
        ] {
            if act(action) {
                chosen = Some(mode);
            }
        }
        if let Some(mode) = chosen {
            if mode == ViewMode::Markdown && md_too_large {
                engine.view_notice = Some(md_msg);
            } else {
                engine.set_view_mode(mode);
            }
            ui.ctx().request_repaint();
        }

        // Line numbers & Line wrap toggle, meaningful in the text views only (hidden in Hex mode)
        if !engine.view_mode.is_bytes() {
            ui.separator();

            // Line numbers toggle, for this stream only
            let show_lines = engine.show_line_numbers;
            let lines_label = if show_lines { "# 123" } else { "# ---" };
            if toggle_button(
                ui,
                theme,
                lines_label,
                show_lines,
                theme.accent_color().into(),
            )
            .on_hover_text(t(lang, "show_lines"))
            .clicked()
                || act(ActionId::LineNumbers)
            {
                engine.set_show_line_numbers(!show_lines);
                ui.ctx().request_repaint();
            }

            // Time delta column toggle, for this stream only. A stream whose timestamps
            // we cannot read keeps the column hidden and says why.
            let delta_tip = if timestamps_unreadable(engine) {
                t(lang, "time_delta_unusable")
            } else {
                t(lang, "tip_time_delta")
            };
            let show_delta = engine.show_time_delta;
            if toggle_button(ui, theme, "Δt", show_delta, theme.accent_color().into())
                .on_hover_text(delta_tip)
                .clicked()
                || act(ActionId::TimeDelta)
            {
                engine.set_show_time_delta(!show_delta);
                ui.ctx().request_repaint();
            }

            // Line wrap toggle (per stream, Alt+W), meaningful in the text views only
            let alt_w = egui::KeyboardShortcut::new(egui::Modifiers::ALT, egui::Key::W);
            let toggled = toggle_button(
                ui,
                theme,
                "↩ Wrap",
                engine.wrap_lines,
                theme.accent_color().into(),
            )
            .on_hover_text(t(lang, "tip_wrap"))
            .clicked()
                || act(ActionId::Wrap)
                || (is_focused && ui.input_mut(|i| i.consume_shortcut(&alt_w)));
            if toggled {
                let row = top_row(engine);
                engine.set_wrap_lines(!engine.wrap_lines, row);
                if !engine.wrap_lines {
                    // Extend mode maps rows to pixels itself: keep the same top row.
                    engine.requested_scroll_y = Some(row as f32 * row_height);
                }
                ui.ctx().request_repaint();
            }
        }

        // Encoding selector (relevant in Text & Markdown modes)
        if !engine.view_mode.is_bytes() {
            let mut curr_enc = engine.encoding;
            egui::ComboBox::from_id_salt(format!("enc_sel_{}", engine.path.display()))
                .selected_text(RichText::new(curr_enc.name()).monospace().size(11.0))
                .width(90.0)
                .show_ui(ui, |ui| {
                    for enc in crate::tail_engine::FileEncoding::all() {
                        if ui
                            .selectable_value(&mut curr_enc, *enc, enc.name())
                            .clicked()
                        {
                            engine.set_encoding(*enc);
                            ui.ctx().request_repaint();
                        }
                    }
                });
            render_ansi_mode_selector(ui, engine, lang);
            if engine.view_mode == crate::tail_engine::ViewMode::Text {
                render_fields_selector(ui, engine, theme, lang);
                // Only on a stream with fields: plain logs keep the bar they had.
                let label = format!("▦ {}", t(lang, "fields_columns"));
                if engine.field_parser().is_some()
                    && toggle_button(
                        ui,
                        theme,
                        &label,
                        engine.columns_shown(),
                        theme.accent_color().into(),
                    )
                    .on_hover_text(t(lang, "tip_fields_columns"))
                    .clicked()
                {
                    engine.set_fields_view(!engine.fields_view());
                    ui.ctx().request_repaint();
                }
            }
            if engine.view_mode != crate::tail_engine::ViewMode::Markdown {
                render_collapse_selector(ui, engine, lang);
                render_context_lines_control(ui, engine, lang);
            }
        }

        // Hex column count selector (multiples of 8: 8, 16, 24, 32...)
        if engine.view_mode == crate::tail_engine::ViewMode::Hex {
            ui.separator();
            ui.label(
                RichText::new(format!("{}:", t(lang, "hex_columns")))
                    .monospace()
                    .size(11.0),
            );
            if ui
                .add_enabled(engine.hex_columns > 8, egui::Button::new(" -8 "))
                .on_hover_text(t(lang, "hex_cols_dec"))
                .on_disabled_hover_text(t(lang, "hex_cols_min_tip"))
                .clicked()
            {
                engine.hex_columns -= 8;
                ui.ctx().request_repaint();
            }
            ui.label(
                RichText::new(format!("{}", engine.hex_columns))
                    .monospace()
                    .strong(),
            );
            if ui
                .add_enabled(engine.hex_columns < 64, egui::Button::new(" +8 "))
                .on_hover_text(t(lang, "hex_cols_inc"))
                .on_disabled_hover_text(t(lang, "hex_cols_max_tip"))
                .clicked()
            {
                engine.hex_columns += 8;
                ui.ctx().request_repaint();
            }
        }

        // ASM architecture: the stream's choice, or the executable's (which wins).
        if engine.view_mode == crate::tail_engine::ViewMode::Asm {
            ui.separator();
            if act(ActionId::AsmArch) {
                engine.set_disasm_arch(engine.asm.arch.next());
            }
            match engine.asm.known_executable() {
                Some(_) => {
                    ui.label(
                        RichText::new(engine.asm.label())
                            .monospace()
                            .size(11.0)
                            .color(theme.secondary_accent()),
                    )
                    .on_hover_text(t(lang, "asm_arch_exe_tip"));
                }
                None => {
                    let mut arch = engine.asm.arch;
                    egui::ComboBox::from_id_salt(format!("asm_arch_{}", engine.path.display()))
                        .selected_text(RichText::new(arch.name()).monospace().size(11.0))
                        .width(80.0)
                        .show_ui(ui, |ui| {
                            for a in crate::disasm::Arch::ALL {
                                ui.selectable_value(&mut arch, a, a.name());
                            }
                        })
                        .response
                        .on_hover_text(t(lang, "asm_arch_tip"));
                    engine.set_disasm_arch(arch);
                }
            }
        }

        ui.separator();

        // Lines count stat (shows filtered count vs total when filtering is active)
        let lines_stat = match engine.view_mode {
            crate::tail_engine::ViewMode::Text | crate::tail_engine::ViewMode::Filtered => {
                let mut stat = if engine.rows_filtered() {
                    format!(
                        "{}: {} / {}",
                        t(lang, "lines"),
                        engine.visible_lines(),
                        engine.total_lines()
                    )
                } else {
                    format!("{}: {}", t(lang, "lines"), engine.total_lines())
                };
                // Repeated entries collapsed: the rows they leave.
                let rows = engine.visible_line_count();
                if rows != engine.visible_lines() {
                    stat.push_str(&format!(
                        " · {}",
                        t(lang, "collapse_rows").replace("{rows}", &group_thousands(rows))
                    ));
                }
                stat
            }
            crate::tail_engine::ViewMode::Hex => {
                format!(
                    "{}: {}",
                    t(lang, "lines"),
                    engine.total_hex_rows(engine.hex_columns)
                )
            }
            crate::tail_engine::ViewMode::Markdown => {
                format!("{}: {}", t(lang, "lines"), engine.total_lines())
            }
            // Where the screen starts, out of the file size (instructions are not counted).
            crate::tail_engine::ViewMode::Asm => {
                format!("0x{:X} / 0x{:X}", engine.asm.top, engine.file_size)
            }
        };
        ui.label(
            RichText::new(lines_stat)
                .monospace()
                .color(theme.text_dim()),
        );

        // Time span of what is on screen, the answer to "which minutes am I looking at",
        // and the control that sets the time range: a click opens its popup.
        if matches!(
            engine.view_mode,
            crate::tail_engine::ViewMode::Text | crate::tail_engine::ViewMode::Filtered
        ) {
            ui.separator();
            crate::ui::time_range::control(ui, engine, theme, lang);
            for (id, display) in [
                (
                    ActionId::TimeDisplayWritten,
                    crate::timestamp::TimeDisplay::Written,
                ),
                (ActionId::TimeDisplayUtc, crate::timestamp::TimeDisplay::Utc),
                (
                    ActionId::TimeDisplayLocal,
                    crate::timestamp::TimeDisplay::Local,
                ),
            ] {
                if act(id) {
                    engine.set_time_display(display);
                }
            }
            render_time_display_menu(ui, engine, theme, lang);
        }

        // Elapsed time of a selection of two or more timed rows.
        if let Some((millis, rows)) = engine.selection_elapsed() {
            ui.separator();
            let text = t(lang, "selection_elapsed")
                .replace("{delta}", &crate::timestamp::format_delta(millis))
                .replace("{n}", &group_thousands(rows));
            ui.label(
                RichText::new(text)
                    .monospace()
                    .size(11.0)
                    .color(theme.accent_color()),
            )
            .on_hover_text(t(lang, "selection_elapsed_tip"));
        }

        // Per-level counters (most severe first), only the levels seen in the file
        if !engine.view_mode.is_bytes() {
            let counts: Vec<(LogLevel, u64)> = LogLevel::ALL
                .iter()
                .rev()
                .map(|l| (*l, engine.level_count(*l)))
                .filter(|(_, n)| *n > 0)
                .collect();
            if !counts.is_empty() {
                ui.separator();
                for (level, n) in counts {
                    ui.label(
                        RichText::new(format!("{} {}", level.short(), n))
                            .monospace()
                            .size(11.0)
                            .color(theme.level_color(level)),
                    )
                    .on_hover_text(t(lang, "level_counts_tip"));
                }
            }
        }

        // Background scan in progress: kind, percentage and hits so far
        if let Some((kind, progress, hits)) = engine.scan_progress() {
            let key = scan_kind_key(kind);
            ui.label(
                RichText::new(format!(
                    "⏳ {} {:.0}% ({})",
                    t(lang, key),
                    (progress * 100.0).clamp(0.0, 100.0),
                    hits
                ))
                .monospace()
                .color(theme.warn_color()),
            );
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(100));
        }
        if engine.auto_bookmarks_capped() {
            let text = t(lang, "auto_bookmarks_capped")
                .replace("{n}", &group_thousands(engine.auto_bookmark_max));
            ui.label(
                RichText::new(format!("ⓘ {text}"))
                    .monospace()
                    .color(theme.warn_color()),
            )
            .on_hover_text(t(lang, "auto_bookmarks_capped_tip"));
        }
        if let Some(notice) = &engine.view_notice {
            ui.label(
                RichText::new(format!("ⓘ {notice}"))
                    .monospace()
                    .color(theme.warn_color()),
            );
        }
        // A rule walk that did not find its line within one frame.
        if let Some(rule) = engine.rule_seek_pattern() {
            ui.label(
                RichText::new(format!(
                    "⏳ {}",
                    t(lang, "rule_nav_seeking").replace("{rule}", rule)
                ))
                .monospace()
                .color(theme.warn_color()),
            )
            .on_hover_text(t(lang, "rule_nav_seeking_tip"));
        }
        if engine.ansi_switch_notice() {
            ui.label(
                RichText::new(format!("ⓘ {}", t(lang, "ansi_switched")))
                    .monospace()
                    .color(theme.warn_color()),
            );
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(500));
        }
        render_compressed_status(ui, engine, theme, lang);
        render_stdin_status(ui, engine, theme, lang);
        render_system_status(ui, engine, theme, lang);
        render_plugin_status(ui, engine, theme, lang);
        render_rotation_status(ui, engine, theme, lang);
        render_clipboard_status(ui, engine, theme, lang);
        render_ssh_status(ui, engine, theme, lang);
        render_listener_status(ui, engine, theme, lang);
        render_debug_status(ui, engine, theme, lang);
        render_eventlog_status(ui, engine, theme, lang);

        // Pattern stream: the pattern, the file being tailed, and the switch notice
        if let Some(glob) = engine.folder.as_ref().map(|f| {
            if f.recursive {
                format!("**/{}", f.patterns_text())
            } else {
                f.patterns_text()
            }
        }) {
            ui.separator();
            let label = match engine.current_file_name() {
                Some(name) => RichText::new(format!("📂* {glob} ▸ {name}"))
                    .monospace()
                    .color(theme.secondary_accent()),
                None => RichText::new(format!("📂* {glob} ▸ {}", t(lang, "pattern_waiting")))
                    .monospace()
                    .color(theme.warn_color()),
            };
            let tip = match &engine.current_file {
                Some(file) => format!("{}\n{}", engine.path.display(), file.display()),
                None => engine.path.display().to_string(),
            };
            ui.label(label).on_hover_text(tip);
            if let Some(name) = engine.active_switch_notice() {
                ui.label(
                    RichText::new(format!("ⓘ {} {name}", t(lang, "pattern_switched")))
                        .monospace()
                        .color(theme.warn_color()),
                );
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_millis(500));
            }
        }

        // The file was deleted: its lines stay until a file of that name comes back.
        if engine.file_removed {
            ui.separator();
            ui.label(
                RichText::new(format!("⚠ {}", t(lang, "file_removed")))
                    .monospace()
                    .color(theme.warn_color()),
            )
            .on_hover_text(t(lang, "file_removed_tip"));
        }

        // Clickable File Size toggle (Bytes -> MB -> GB -> Hex -> Bytes)
        let size_str = engine.format_size();
        let size_btn = ui
            .button(
                RichText::new(format!("📦 {}", size_str))
                    .monospace()
                    .color(theme.secondary_accent()),
            )
            .on_hover_text(t(lang, "tip_size_unit"));
        if size_btn.clicked() {
            engine.next_size_unit();
            *new_size_unit = Some(engine.size_unit);
            ui.ctx().request_repaint();
        }

        if engine.throughput_bps > 0.0 {
            ui.separator();
            ui.label(
                RichText::new(format!(
                    "{}: {:.1} KB/s",
                    t(lang, "throughput"),
                    engine.throughput_bps / 1024.0
                ))
                .monospace()
                .color(theme.secondary_accent()),
            );
        }

        ui.separator();
        ui.label(RichText::new("🔍").monospace());
        let search_id = egui::Id::unique("log_search_input").with(&engine.path);
        let has_query = !search_query.trim().is_empty();
        let match_count = engine.active_match_count();

        // The mode: text, a regex, or a multi-line regex, with the case toggle of the
        // regex modes.
        use crate::tail_engine::SearchMode;
        let mode = engine.search_mode;
        let regex = mode.is_regex();
        let (mode_label, mode_tip) = match mode {
            SearchMode::Text => ("ab", "search_mode_text_tip"),
            SearchMode::Regex => (".*", "search_mode_regex_tip"),
            SearchMode::Multiline => (".*⤶", "search_mode_multiline_tip"),
        };
        let mode_text = if regex {
            RichText::new(mode_label)
                .monospace()
                .strong()
                .color(theme.accent_color())
        } else {
            RichText::new(mode_label)
                .monospace()
                .color(theme.text_dim())
        };
        if ui
            .small_button(mode_text)
            .on_hover_text(t(lang, mode_tip))
            .clicked()
        {
            let next = match mode {
                SearchMode::Text => SearchMode::Regex,
                SearchMode::Regex => SearchMode::Multiline,
                SearchMode::Multiline => SearchMode::Text,
            };
            engine.set_search_mode(next, engine.search_case_sensitive);
        }
        if regex {
            let case = engine.search_case_sensitive;
            let case_text = if case {
                RichText::new("Aa")
                    .monospace()
                    .strong()
                    .color(theme.accent_color())
            } else {
                RichText::new("Aa").monospace().color(theme.text_dim())
            };
            if ui
                .small_button(case_text)
                .on_hover_text(t(lang, "case_sensitive_tip"))
                .clicked()
            {
                engine.set_search_mode(engine.search_mode, !case);
            }
        }
        let extra_controls_w = if has_query { 278.0 } else { 128.0 };
        let box_w = (ui.available_width() - extra_controls_w).clamp(160.0, 360.0);
        let mut search_edit = egui::TextEdit::singleline(search_query)
            .hint_text(t(
                lang,
                if regex {
                    "search_regex_placeholder"
                } else {
                    "search_placeholder"
                },
            ))
            .desired_width(box_w)
            .id(search_id);
        if regex {
            search_edit = search_edit.font(egui::TextStyle::Monospace);
        }
        if engine.search_error.is_some() {
            search_edit = search_edit.text_color(theme.error_color().into());
        }
        let search_resp = ui.add(search_edit);
        if engine.search_skipped > 0 {
            ui.label(
                RichText::new(format!("⚠ {}", engine.search_skipped))
                    .monospace()
                    .color(theme.warn_color()),
            )
            .on_hover_text(
                t(lang, "search_skipped_tip")
                    .replace("{0}", &crate::multiline_search::MAX_HIT_LINES.to_string()),
            );
        }
        let search_resp = match &engine.search_error {
            Some(e) => {
                search_resp.on_hover_text(format!("{}\n{e}", t(lang, "search_regex_invalid")))
            }
            None => search_resp.on_hover_text(t(lang, "tip_search_box")),
        };
        if search_resp.changed() {
            engine.search_edited_at = Some(Instant::now());
        }
        // Search every open stream with this query (the app opens the Find results tab).
        if ui
            .small_button(RichText::new("🔎").monospace())
            .on_hover_text(t(lang, "tip_find_all"))
            .clicked()
        {
            engine.find_all_request = true;
        }
        // Keep this search: highlighted with the others in its colour, walked by F3 once
        // the box is empty.
        if ui
            .small_button(RichText::new("📌").monospace())
            .on_hover_text(t(lang, "named_keep_tip"))
            .clicked()
        {
            match engine.keep_search(search_query) {
                Ok(_) => {
                    search_query.clear();
                    engine.update_search("");
                }
                Err(crate::named_search::KeepError::Full) => {
                    engine.view_notice = Some(t(lang, "named_full").to_string());
                }
                Err(_) => {}
            }
        }

        // Ctrl+F in the focused stream: requests focus on its search input and selects all text
        let ctrl_f = egui::KeyboardShortcut::new(egui::Modifiers::CTRL, egui::Key::F);
        if act(ActionId::SearchFocus)
            || (is_focused && ui.input_mut(|i| i.consume_shortcut(&ctrl_f)))
        {
            // Characters selected inside a row become the query, as editors do.
            if let Some(text) = engine
                .char_selection
                .as_ref()
                .filter(|_| !search_resp.has_focus())
                .map(CharSelection::selected)
                .filter(|t| !t.is_empty() && t.chars().count() <= 256 && !t.contains('\n'))
            {
                *search_query = text.to_string();
                engine.search_edited_at = Some(Instant::now());
            }
            ui.ctx().memory_mut(|m| m.request_focus(search_id));
            let mut state =
                egui::text_edit::TextEditState::load(ui.ctx(), search_id).unwrap_or_default();
            state
                .cursor
                .set_char_range(Some(egui::text::CCursorRange::two(
                    egui::text::CCursor::new(0),
                    egui::text::CCursor::new(search_query.chars().count()),
                )));
            state.store(ui.ctx(), search_id);
            ui.ctx().request_repaint();
        }

        // Escape inside the search input box: releases focus and restores log navigation
        if search_resp.has_focus()
            && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
        {
            ui.ctx().memory_mut(|m| m.stop_text_input());
            ui.ctx().request_repaint();
        }

        // ArrowUp / ArrowDown / PageUp / PageDown inside search input box for seamless navigation
        if search_resp.has_focus() {
            if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown)) {
                if let Some(target) = engine.search_next(sound_enabled) {
                    scroll_to_target(engine, target);
                    push_search_history(search_history, search_query);
                } else {
                    scroll_lines(engine, 1);
                }
                ui.ctx().request_repaint();
            }
            if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp)) {
                if let Some(target) = engine.search_prev(sound_enabled) {
                    scroll_to_target(engine, target);
                    push_search_history(search_history, search_query);
                } else {
                    scroll_lines(engine, -1);
                }
                ui.ctx().request_repaint();
            }
            if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::PageDown)) {
                scroll_pages(engine, 1);
                ui.ctx().request_repaint();
            }
            if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::PageUp)) {
                scroll_pages(engine, -1);
                ui.ctx().request_repaint();
            }
        }

        // Enter / Shift+Enter inside the search input box
        if search_resp.has_focus() {
            let enter_pressed =
                ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter));
            let shift_enter_pressed =
                ui.input_mut(|i| i.consume_key(egui::Modifiers::SHIFT, egui::Key::Enter));
            if enter_pressed || shift_enter_pressed {
                // Enter must act on the query as typed, even inside the debounce window
                engine.search_edited_at = None;
                engine.update_search(search_query);
                let target_line = if shift_enter_pressed {
                    engine.search_prev(sound_enabled)
                } else {
                    engine.search_next(sound_enabled)
                };
                if let Some(target) = target_line {
                    scroll_to_target(engine, target);
                    push_search_history(search_history, search_query);
                    ui.ctx().request_repaint();
                }
            }
        }

        render_scope_chip(ui, engine, theme, lang);
        // A merged view: one check box per source, in its chip colour.
        if let Some(merged) = engine.merged.as_mut() {
            ui.separator();
            let mut toggle = None;
            for (i, s) in merged.sources.iter().enumerate() {
                let mut on = s.enabled;
                let label = RichText::new(format!("▌{}", s.name))
                    .monospace()
                    .size(11.0)
                    .color(merged_source_color(i));
                if ui
                    .checkbox(&mut on, label)
                    .on_hover_text(format!(
                        "{}\n{}",
                        s.path.display(),
                        t(lang, "merge_source_tip")
                    ))
                    .changed()
                {
                    toggle = Some((i, on));
                }
            }
            if let Some((i, on)) = toggle {
                merged.set_enabled(i, on);
                ui.ctx().request_repaint();
            }
            if let Some(stopped) = merged.stopped {
                let key = match stopped {
                    crate::filter_tab::Stopped::SourceClosed => "filter_tab_source_closed",
                    crate::filter_tab::Stopped::Full => "filter_tab_full",
                    crate::filter_tab::Stopped::WriteFailed => "filter_tab_write_failed",
                };
                ui.label(
                    RichText::new(format!("⋈ {}", t(lang, key)))
                        .monospace()
                        .size(11.0)
                        .color(theme.warn_color()),
                );
            }
        }
        if let Some(stopped) = engine.derived.as_ref().and_then(|d| d.stopped) {
            let key = match stopped {
                crate::filter_tab::Stopped::SourceClosed => "filter_tab_source_closed",
                crate::filter_tab::Stopped::Full => "filter_tab_full",
                crate::filter_tab::Stopped::WriteFailed => "filter_tab_write_failed",
            };
            ui.label(
                RichText::new(format!("⧉ {}", t(lang, key)))
                    .monospace()
                    .size(11.0)
                    .color(theme.warn_color()),
            );
        }

        // Match counter & Next/Prev navigation buttons
        if has_query {
            if match_count == 0 {
                ui.label(
                    RichText::new("[0 / 0]")
                        .monospace()
                        .color(theme.warn_color()),
                );
            } else {
                let current_1based = engine.current_match_idx.map(|i| i + 1).unwrap_or(0);
                // The true total: past the cap the hits are counted, not listed.
                let in_range = if engine.search_scope().is_all() {
                    String::new()
                } else {
                    format!(" {}", t(lang, "scope_in_range"))
                };
                let counter = ui.label(
                    RichText::new(format!(
                        "[{} / {}{in_range}]",
                        current_1based,
                        group_thousands(engine.search_total())
                    ))
                    .monospace()
                    .strong()
                    .color(theme.accent_color()),
                );
                if engine.search_capped() {
                    let note = capped_note(lang);
                    counter.on_hover_text(&note);
                    ui.label(
                        RichText::new(format!("({note})"))
                            .monospace()
                            .size(11.0)
                            .color(theme.warn_color()),
                    );
                }
                // Prev button (Shift+F3)
                if ui
                    .button(RichText::new("▲").monospace())
                    .on_hover_text(t(lang, "search_prev"))
                    .clicked()
                {
                    if let Some(target) = engine.search_prev(sound_enabled) {
                        scroll_to_target(engine, target);
                        push_search_history(search_history, search_query);
                        ui.ctx().request_repaint();
                    }
                }
                // Next button (F3)
                if ui
                    .button(RichText::new("▼").monospace())
                    .on_hover_text(t(lang, "search_next"))
                    .clicked()
                {
                    if let Some(target) = engine.search_next(sound_enabled) {
                        scroll_to_target(engine, target);
                        push_search_history(search_history, search_query);
                        ui.ctx().request_repaint();
                    }
                }
            }
        }

        // Search results pane toggle (a global preference, shown while a query is active)
        if toggle_button(
            ui,
            theme,
            "☰",
            search_view.search_pane,
            theme.accent_color().into(),
        )
        .on_hover_text(t(lang, "tip_search_pane"))
        .clicked()
        {
            search_view.search_pane = !search_view.search_pane;
            ui.ctx().request_repaint();
        }

        // Search History dropdown menu (last 10 searches)
        ui.menu_button("🕒", |ui| {
            ui.set_max_width(280.0);
            if search_history.is_empty() {
                ui.label(
                    RichText::new(t(lang, "no_recent_files"))
                        .monospace()
                        .color(theme.text_dim()),
                );
            } else {
                let mut selected = None;
                for query_item in search_history.iter() {
                    if ui.button(RichText::new(query_item).monospace()).clicked() {
                        selected = Some(query_item.clone());
                        ui.close();
                    }
                }
                if let Some(chosen) = selected {
                    *search_query = chosen;
                    engine.update_search(search_query);
                    if let Some(target) = engine.current_search_line() {
                        scroll_to_target(engine, target);
                    }
                    ui.ctx().request_repaint();
                }
            }
        })
        .response
        .on_hover_text(t(lang, "search_history"));

        if !search_query.is_empty()
            && (ui
                .button("✖")
                .on_hover_text(t(lang, "clear_search"))
                .clicked()
                || act(ActionId::SearchClear))
        {
            search_query.clear();
            engine.update_search(search_query);
            ui.ctx().memory_mut(|m| m.request_focus(search_id));
            ui.ctx().request_repaint();
        }

        // Open filter as new tab (palette): handled by the app, as the menu entry is.
        if act(ActionId::FilterTab) {
            engine.filter_tab_request = true;
        }

        // Hide lines (CTRL + H): the selected rows, else the anchor row, leave the view.
        let ctrl_h = egui::KeyboardShortcut::new(egui::Modifiers::COMMAND, egui::Key::H);
        if (act(ActionId::HideLines)
            || (is_focused && ui.input_mut(|i| i.consume_shortcut(&ctrl_h))))
            && engine.context_line().is_none()
        {
            // The selection (Ctrl+A included), else the anchor row.
            let row = (!engine.has_selection())
                .then_some(engine.selection_anchor)
                .flatten();
            engine.hide_selection_or_row(row);
        }

        // Show in context (CTRL + K): the selected line in the full log, or back.
        let ctrl_k = egui::KeyboardShortcut::new(egui::Modifiers::COMMAND, egui::Key::K);
        if act(ActionId::LeaveContext) {
            engine.leave_context();
        } else if act(ActionId::ShowContext)
            || (is_focused && ui.input_mut(|i| i.consume_shortcut(&ctrl_k)))
        {
            if engine.context_line().is_some() {
                engine.leave_context();
            } else if let Some(line) = engine
                .selection_anchor
                .or_else(|| engine.selection.iter().next().copied())
            {
                match engine.derived.as_ref().and_then(|d| d.source_line(line)) {
                    Some(source_line) => engine.source_context_request = Some(source_line),
                    None => {
                        engine.enter_context(line);
                    }
                }
            }
        }

        // Go to line (Ctrl+G): inline box, Enter jumps, Esc closes. Not with Shift, which
        // egui would match too: CTRL + SHIFT + G opens the Patterns tab.
        let ctrl_g = egui::KeyboardShortcut::new(egui::Modifiers::COMMAND, egui::Key::G);
        let goto_id = egui::Id::unique("goto_line_input").with(&engine.path);
        if act(ActionId::GoToLine)
            || (is_focused && ui.input_mut(|i| !i.modifiers.shift && i.consume_shortcut(&ctrl_g)))
        {
            engine.goto_open = true;
            engine.goto_input.clear();
            engine.goto_notice = None;
            engine.cancel_goto_time();
            ui.ctx().memory_mut(|m| m.request_focus(goto_id));
        }
        if engine.goto_open {
            ui.separator();
            ui.label(
                RichText::new(format!("⇢ {}:", t(lang, "goto_label")))
                    .monospace()
                    .size(11.0)
                    .color(theme.accent_color()),
            );
            let resp = ui.add(
                egui::TextEdit::singleline(&mut engine.goto_input)
                    .hint_text(if engine.view_mode == crate::tail_engine::ViewMode::Asm {
                        t(lang, "asm_goto_hint")
                    } else {
                        t(lang, "goto_hint")
                    })
                    .desired_width(130.0)
                    .id(goto_id),
            );
            let enter = resp.has_focus()
                && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter));
            let esc = resp.has_focus()
                && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
            // Where to land: the target entered now, or a time jump that waited for the
            // background timing and has just been resolved.
            let mut landed = engine.take_goto_time_result();
            // `#tag`: the stream's tags as suggestions, a click jumps like Enter.
            let mut tag_jump = enter && engine.goto_input.trim_start().starts_with('#');
            if engine.goto_input.trim_start().starts_with('#') {
                let typed = engine
                    .goto_input
                    .trim()
                    .trim_start_matches('#')
                    .to_lowercase();
                let suggestions: Vec<(String, usize)> = engine
                    .bookmark_tag_counts()
                    .into_iter()
                    .filter(|(tag, _)| tag.starts_with(&typed))
                    .take(8)
                    .collect();
                for (tag, count) in suggestions {
                    if ui
                        .small_button(RichText::new(format!("#{tag} ({count})")).monospace())
                        .clicked()
                    {
                        engine.goto_input = format!("#{tag}");
                        tag_jump = true;
                    }
                }
            }
            if tag_jump {
                // The next bookmark carrying the tag after the selected (or top) row.
                let from = engine
                    .selection_bounds()
                    .map(|(first, _)| first)
                    .or_else(|| engine.get_actual_line_idx(top_row(engine)))
                    .unwrap_or(0);
                let typed = engine.goto_input.trim().to_string();
                let found = crate::bookmark_report::normalize_tag(&typed)
                    .and_then(|tag| engine.bookmark_next_tagged(from, &tag));
                match found {
                    Some((line, wrapped)) => {
                        if wrapped && sound_enabled {
                            crate::audio::SoundAlertPreset::Beep.play();
                        }
                        engine.goto_notice = None;
                        engine.reveal_line(line);
                        scroll_to_target(engine, line);
                        engine.select_row(line);
                        engine.goto_open = false;
                        ui.ctx().memory_mut(|m| m.stop_text_input());
                        ui.ctx().request_repaint();
                    }
                    None => {
                        engine.goto_notice = Some(
                            t(lang, "goto_no_tag").replace("{tag}", typed.trim_start_matches('#')),
                        );
                    }
                }
            } else if enter && engine.view_mode == crate::tail_engine::ViewMode::Asm {
                if engine.asm_go_to(&engine.goto_input.clone()) {
                    engine.follow_tail = false;
                    engine.goto_notice = None;
                    engine.goto_open = false;
                    ui.ctx().memory_mut(|m| m.stop_text_input());
                    ui.ctx().request_repaint();
                } else {
                    engine.goto_notice = Some(t(lang, "goto_invalid").to_string());
                }
            } else if enter {
                let current_line = engine.get_actual_line_idx(top_row(engine)).unwrap_or(0);
                match engine.resolve_goto(&engine.goto_input.clone(), current_line) {
                    Some(target) if target.waiting => engine.goto_notice = None,
                    result => landed = Some(result),
                }
            }
            match landed {
                Some(Some(target)) => {
                    engine.goto_notice = if target.hidden {
                        Some(format!(
                            "{} {} {}",
                            target.requested + 1,
                            t(lang, "goto_hidden"),
                            target.line + 1
                        ))
                    } else {
                        None
                    };
                    // The exact line: a collapsed group hiding it is expanded.
                    engine.reveal_line(target.line);
                    scroll_to_target(engine, target.line);
                    engine.select_row(target.line);
                    if !target.hidden {
                        engine.goto_open = false;
                        ui.ctx().memory_mut(|m| m.stop_text_input());
                    }
                    ui.ctx().request_repaint();
                }
                Some(None) => {
                    engine.goto_notice = Some(t(lang, "goto_invalid").to_string());
                }
                None => {}
            }
            if esc {
                // Drops a time jump still waiting; the timing itself goes on.
                engine.cancel_goto_time();
                engine.goto_open = false;
                engine.goto_notice = None;
                ui.ctx().memory_mut(|m| m.stop_text_input());
            }
            if engine.goto_time_waiting() {
                // The jump happens when the stream is timed: show how far that is.
                let waiting = match engine.scan_progress() {
                    Some((crate::scan_job::ScanKind::Timestamps, progress, _)) => format!(
                        "⏳ {} {:.0}%",
                        t(lang, "scan_timestamps"),
                        (progress * 100.0).clamp(0.0, 100.0)
                    ),
                    _ => format!("⏳ {}...", t(lang, "scan_timestamps")),
                };
                ui.label(
                    RichText::new(waiting)
                        .monospace()
                        .size(11.0)
                        .color(theme.warn_color()),
                );
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_millis(100));
            } else if let Some(notice) = &engine.goto_notice {
                ui.label(
                    RichText::new(notice)
                        .monospace()
                        .size(11.0)
                        .color(theme.warn_color()),
                );
            }
        }

        // Bookmark note (row context menu): one line, Enter saves, Esc cancels.
        if let Some(mut editor) = engine.note_editor.take() {
            ui.separator();
            ui.label(
                RichText::new(format!(
                    "✏ {} {}:",
                    t(lang, "bookmark_note_label"),
                    editor.line + 1
                ))
                .monospace()
                .size(11.0)
                .color(theme.accent_color()),
            );
            let resp = ui.add(
                egui::TextEdit::singleline(&mut editor.text)
                    .hint_text(t(lang, "bookmark_note_hint"))
                    .char_limit(crate::tail_engine::MAX_NOTE_CHARS)
                    .desired_width(260.0)
                    .id(egui::Id::unique("bookmark_note_input").with(&engine.path)),
            );
            if editor.focus {
                // Opened from the context menu last frame, before the field existed.
                resp.request_focus();
                editor.focus = false;
            }
            // A single-line field gives the focus up on Enter and on Esc.
            let active = resp.has_focus() || resp.lost_focus();
            let enter = active && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let esc = active && ui.input(|i| i.key_pressed(egui::Key::Escape));
            if enter {
                engine.set_bookmark_note(editor.line, &editor.text);
                ui.ctx().request_repaint();
            } else if !esc {
                engine.note_editor = Some(editor);
            }
        }

        // Export menu: visible lines, or the search matches, to a text file
        if act(ActionId::ExportVisible) {
            engine.export_request = Some(crate::export::Scope::Visible);
        }
        if act(ActionId::ExportMatches) {
            engine.export_request = Some(crate::export::Scope::Matches);
        }
        if act(ActionId::BookmarkReport) {
            engine.report_request = true;
        }
        ui.menu_button("💾", |ui| {
            ui.set_max_width(260.0);
            if ui
                .button(RichText::new(t(lang, "export_visible")).monospace())
                .clicked()
            {
                engine.export_request = Some(crate::export::Scope::Visible);
                ui.close();
            }
            if has_query
                && ui
                    .button(RichText::new(t(lang, "export_matches")).monospace())
                    .clicked()
            {
                engine.export_request = Some(crate::export::Scope::Matches);
                ui.close();
            }
            if ui
                .add_enabled(
                    engine.is_filter_active(),
                    egui::Button::new(
                        RichText::new(format!("⧉ {}", t(lang, "filter_tab_open"))).monospace(),
                    ),
                )
                .on_disabled_hover_text(t(lang, "filter_tab_no_filter"))
                .clicked()
            {
                engine.filter_tab_request = true;
                ui.close();
            }
            if ui
                .button(RichText::new(format!("📊 {}", t(lang, "stats_open"))).monospace())
                .on_hover_text(t(lang, "stats_open_tip"))
                .clicked()
            {
                engine.stats_request = Some(None);
                ui.close();
            }
            if ui
                .button(RichText::new(format!("⏱ {}", t(lang, "ops_open"))).monospace())
                .on_hover_text(t(lang, "ops_open_tip"))
                .clicked()
            {
                engine.ops_request = Some(None);
                ui.close();
            }
            if ui
                .button(RichText::new(format!("🧮 {}", t(lang, "query_open"))).monospace())
                .on_hover_text(t(lang, "query_open_tip"))
                .clicked()
            {
                engine.query_request = true;
                ui.close();
            }
            if ui
                .button(RichText::new(format!("⧉ {}", t(lang, "patterns_open"))).monospace())
                .on_hover_text(t(lang, "patterns_open_tip"))
                .clicked()
            {
                engine.patterns_request = true;
                ui.close();
            }
            if ui
                .button(RichText::new(format!("✂ {}", t(lang, "split_open"))).monospace())
                .on_hover_text(t(lang, "split_tip"))
                .clicked()
            {
                engine.split_request = true;
                ui.close();
            }
            if engine.merged.is_none()
                && ui
                    .button(RichText::new(format!("⋈ {}", t(lang, "merge_open"))).monospace())
                    .on_hover_text(t(lang, "merge_desc"))
                    .clicked()
            {
                engine.merged_request = true;
                ui.close();
            }
            if engine.has_bookmarks() {
                ui.separator();
                if ui
                    .button(
                        RichText::new(format!("📝 {}", t(lang, "bookmark_report_menu")))
                            .monospace(),
                    )
                    .clicked()
                {
                    engine.report_request = true;
                    ui.close();
                }
                if ui
                    .button(RichText::new(t(lang, "clear_bookmarks")).monospace())
                    .clicked()
                {
                    engine.clear_bookmarks();
                    ui.close();
                }
            }
            // External tools on the current row (last clicked, search hit, or last line)
            if !external_tools.is_empty() {
                ui.separator();
                ui.label(
                    RichText::new(t(lang, "ext_tools_menu"))
                        .monospace()
                        .small()
                        .color(theme.text_dim()),
                );
                let mut run: Option<usize> = None;
                for (ti, tool) in external_tools.iter().enumerate() {
                    if ui
                        .button(RichText::new(format!("▶ {}", tool.name)).monospace())
                        .clicked()
                    {
                        run = Some(ti);
                        ui.close();
                    }
                }
                if let Some(ti) = run {
                    if let Some(row) = engine.current_row() {
                        run_tool_on_row(engine, &external_tools[ti], tool_runner, row, lang);
                    }
                }
            }
        })
        .response
        .on_hover_text(t(lang, "export_tip"));

        // Stream shortcuts of the focused stream: when no input has the keyboard, and also
        // while its search results pane has it (the pane is part of the stream's panel).
        let keyboard_free = !ui.ctx().egui_wants_keyboard_input();
        let pane_focused =
            crate::ui::hit_list::HitList::has_focus(ui.ctx(), search_pane_id(engine));
        // A palette action counts as the key press, whatever has the keyboard.
        let keys_ok = is_focused && (keyboard_free || pane_focused);
        {
            // Ctrl+A selects every visible row, Ctrl+C copies the selection (or the
            // current search hit) as plain text.
            let ctrl_a = egui::KeyboardShortcut::new(egui::Modifiers::COMMAND, egui::Key::A);
            let ctrl_c = egui::KeyboardShortcut::new(egui::Modifiers::COMMAND, egui::Key::C);
            if act(ActionId::SelectAll)
                || (keys_ok && ui.input_mut(|i| i.consume_shortcut(&ctrl_a)))
            {
                engine.select_all_visible();
                ui.ctx().request_repaint();
            }
            if act(ActionId::Copy) || (keys_ok && ui.input_mut(|i| i.consume_shortcut(&ctrl_c))) {
                // The characters selected inside a row first, else the selected rows.
                let chars = engine
                    .char_selection
                    .as_ref()
                    .filter(|sel| !sel.is_empty())
                    .map(|sel| sel.selected().to_string());
                let asm = (engine.view_mode == crate::tail_engine::ViewMode::Asm)
                    .then(|| engine.asm_selection_text())
                    .flatten();
                if let Some(text) = asm.or(chars).or_else(|| engine.copy_selection_text()) {
                    ui.ctx().copy_text(text);
                }
            }
            // With a caret in this stream, SHIFT + arrows / Home / End move its head
            // (CTRL + SHIFT by words); without one these keys keep their meaning.
            if keys_ok && engine.char_selection.is_some() {
                let shift = egui::Modifiers::SHIFT;
                let word = egui::Modifiers::COMMAND | egui::Modifiers::SHIFT;
                for (modifiers, key, step) in [
                    (word, egui::Key::ArrowLeft, CaretStep::WordLeft),
                    (word, egui::Key::ArrowRight, CaretStep::WordRight),
                    (shift, egui::Key::ArrowLeft, CaretStep::Left),
                    (shift, egui::Key::ArrowRight, CaretStep::Right),
                    (shift, egui::Key::Home, CaretStep::Home),
                    (shift, egui::Key::End, CaretStep::End),
                ] {
                    if ui.input_mut(|i| i.consume_key(modifiers, key)) {
                        if let Some(sel) = engine.char_selection.as_mut() {
                            sel.move_head(step);
                        }
                        ui.ctx().request_repaint();
                    }
                }
            }
            // CTRL + SHIFT + N sends the selected rows (or the current hit) to the
            // scratchpad, with a reference line.
            let ctrl_shift_n = egui::KeyboardShortcut::new(
                egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
                egui::Key::N,
            );
            if act(ActionId::ScratchpadSend)
                || (keys_ok && ui.input_mut(|i| i.consume_shortcut(&ctrl_shift_n)))
            {
                engine.scratch_request = Some(true);
            }
            // CTRL + SHIFT + D cycles the collapse of repeated lines (text view only; a
            // text field with the keyboard keeps its keys, see `keyboard_free`).
            let ctrl_shift_d = egui::KeyboardShortcut::new(
                egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
                egui::Key::D,
            );
            let text_view = !matches!(
                engine.view_mode,
                crate::tail_engine::ViewMode::Hex
                    | crate::tail_engine::ViewMode::Markdown
                    | crate::tail_engine::ViewMode::Asm
            );
            // CTRL + SHIFT + G opens the Patterns of the stream (text view only).
            let ctrl_shift_g = egui::KeyboardShortcut::new(
                egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
                egui::Key::G,
            );
            if text_view
                && (act(ActionId::Patterns)
                    || (keys_ok && ui.input_mut(|i| i.consume_shortcut(&ctrl_shift_g))))
            {
                engine.patterns_request = true;
            }
            if text_view
                && (act(ActionId::Collapse)
                    || (keys_ok && ui.input_mut(|i| i.consume_shortcut(&ctrl_shift_d))))
            {
                engine.set_collapse_mode(engine.collapse_mode().next());
                ui.ctx().request_repaint();
            }
            // Bookmarks: Ctrl+F2 toggles on the current row, F2 / Shift+F2 navigate.
            let ctrl_f2 = egui::KeyboardShortcut::new(egui::Modifiers::COMMAND, egui::Key::F2);
            let shift_f2 = egui::KeyboardShortcut::new(egui::Modifiers::SHIFT, egui::Key::F2);
            let plain_f2 = egui::KeyboardShortcut::new(egui::Modifiers::NONE, egui::Key::F2);
            let current_row = || -> usize {
                let top = top_row(engine);
                engine
                    .selection
                    .iter()
                    .next()
                    .copied()
                    .or(engine.current_search_line())
                    .or_else(|| engine.get_actual_line_idx(top))
                    .unwrap_or(0)
            };
            if act(ActionId::BookmarkToggle)
                || (keys_ok && ui.input_mut(|i| i.consume_shortcut(&ctrl_f2)))
            {
                let row = current_row();
                engine.toggle_bookmark(row);
                ui.ctx().request_repaint();
            } else if act(ActionId::BookmarkPrev)
                || (keys_ok && ui.input_mut(|i| i.consume_shortcut(&shift_f2)))
            {
                let row = current_row();
                if let Some(target) = engine.bookmark_prev(row) {
                    scroll_to_target(engine, target);
                    engine.select_row(target);
                    ui.ctx().request_repaint();
                }
            } else if act(ActionId::BookmarkNext)
                || (keys_ok && ui.input_mut(|i| i.consume_shortcut(&plain_f2)))
            {
                let row = current_row();
                if let Some(target) = engine.bookmark_next(row) {
                    scroll_to_target(engine, target);
                    engine.select_row(target);
                    ui.ctx().request_repaint();
                }
            } else if act(ActionId::OutOfOrderNext) || act(ActionId::OutOfOrderPrev) {
                let forward = act(ActionId::OutOfOrderNext);
                if let Some(target) = engine.walk_out_of_order(forward) {
                    scroll_to_target(engine, target);
                    ui.ctx().request_repaint();
                }
            }
            // F4 / SHIFT + F4: next / previous line of the navigation rule, from the
            // selected row or the top row (the walk itself runs at the top of the frame).
            let shift_f4 = egui::KeyboardShortcut::new(egui::Modifiers::SHIFT, egui::Key::F4);
            let plain_f4 = egui::KeyboardShortcut::new(egui::Modifiers::NONE, egui::Key::F4);
            let line_view = !matches!(
                engine.view_mode,
                crate::tail_engine::ViewMode::Hex
                    | crate::tail_engine::ViewMode::Markdown
                    | crate::tail_engine::ViewMode::Asm
            );
            let rule_prev = act(ActionId::RulePrev)
                || (keys_ok && line_view && ui.input_mut(|i| i.consume_shortcut(&shift_f4)));
            let rule_next = !rule_prev
                && (act(ActionId::RuleNext)
                    || (keys_ok && line_view && ui.input_mut(|i| i.consume_shortcut(&plain_f4))));
            if rule_prev || rule_next {
                let from = engine
                    .selection_anchor
                    .or_else(|| engine.selection.iter().next().copied())
                    .or_else(|| engine.get_actual_line_idx(top_row(engine)))
                    .unwrap_or(0);
                if let Err(crate::tail_engine::RuleNavError::NoRuleOnRow) =
                    engine.start_rule_seek(None, rule_next, from)
                {
                    engine.view_notice = Some(t(lang, "rule_nav_no_rule").to_string());
                }
                ui.ctx().request_repaint();
            }
            // CTRL + SHIFT + O: the logging statement that wrote the row (the app looks it up).
            let log_src_key = egui::KeyboardShortcut::new(
                egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
                egui::Key::O,
            );
            if act(ActionId::LogStatement)
                || (keys_ok && line_view && ui.input_mut(|i| i.consume_shortcut(&log_src_key)))
            {
                engine.log_statement_request = engine
                    .selection_anchor
                    .or_else(|| engine.selection.iter().next().copied())
                    .or_else(|| engine.get_actual_line_idx(top_row(engine)));
            }
            // ALT + ] / ALT + [: the next / previous line of the row's operation id.
            let op_next_key =
                egui::KeyboardShortcut::new(egui::Modifiers::ALT, egui::Key::CloseBracket);
            let op_prev_key =
                egui::KeyboardShortcut::new(egui::Modifiers::ALT, egui::Key::OpenBracket);
            let op_prev = act(ActionId::OperationPrev)
                || (keys_ok && line_view && ui.input_mut(|i| i.consume_shortcut(&op_prev_key)));
            let op_next = !op_prev
                && (act(ActionId::OperationNext)
                    || (keys_ok
                        && line_view
                        && ui.input_mut(|i| i.consume_shortcut(&op_next_key))));
            if op_prev || op_next {
                let from = engine
                    .selection_anchor
                    .or_else(|| engine.selection.iter().next().copied())
                    .or_else(|| engine.get_actual_line_idx(top_row(engine)))
                    .unwrap_or(0);
                use crate::operation_jump::OpJump;
                match engine.next_same_operation(from, op_next) {
                    OpJump::Found(line, _) => engine.select_row(line),
                    OpJump::NoId => {
                        engine.view_notice = Some(t(lang, "op_jump_no_id").to_string());
                    }
                    OpJump::NotFound(id) => {
                        engine.view_notice = Some(t(lang, "op_jump_not_found").replace("{0}", &id));
                    }
                }
                ui.ctx().request_repaint();
            }
            // Esc on the rows: clears a character selection first (a bare caret goes
            // without using the key, so Esc still does what it did before).
            if keys_ok && engine.char_selection.is_some() {
                let non_empty = engine
                    .char_selection
                    .as_ref()
                    .is_some_and(|sel| !sel.is_empty());
                if non_empty {
                    if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
                        engine.char_selection = None;
                    }
                } else if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    engine.char_selection = None;
                }
            }
            // Esc on the rows: stops a rule walk, else clears the outlined token (before
            // it leaves the context view, below).
            if keys_ok
                && (engine.rule_seek_pattern().is_some() || engine.selection_token().is_some())
                && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
                && !engine.cancel_rule_seek()
            {
                engine.clear_selection_token();
            }
        }
        // Row context menu entries run from the palette on the row a stream-menu action
        // applies to (`TailEngine::current_row`).
        if let Some(action) = palette_action {
            apply_row_action(ui, engine, action, filter_presets, preset_events);
        }
        // Main-view navigation keys: not while the results pane (or an input) has them.
        if is_focused && keyboard_free {
            ui.input(|i| {
                // Space toggles follow on this stream only, and never while a text field
                // has the keyboard (a space typed in a filter used to toggle every stream).
                // A compressed stream is a static snapshot: follow stays off.
                if i.key_pressed(egui::Key::Space) && !i.modifiers.any() && !engine.is_compressed()
                {
                    engine.follow_tail = !engine.follow_tail;
                }
                // Ctrl + Home: Jump to top
                if i.modifiers.ctrl && i.key_pressed(egui::Key::Home) {
                    scroll_top(engine);
                }
                // Ctrl + End: Jump to bottom & follow
                if i.modifiers.ctrl && i.key_pressed(egui::Key::End) {
                    scroll_bottom(engine);
                }
                // Home (horizontal start)
                if !i.modifiers.ctrl && i.key_pressed(egui::Key::Home) {
                    engine.requested_scroll_x = Some(0.0);
                }
                // End (horizontal end)
                if !i.modifiers.ctrl && i.key_pressed(egui::Key::End) {
                    let target_x =
                        (engine.max_detected_width - ui.available_width() + 100.0).max(0.0);
                    engine.requested_scroll_x = Some(target_x);
                }
                // Arrow navigation
                // Arrow navigation (Ctrl + Left/Right moves by 5x)
                let h_step = if i.modifiers.ctrl { 200.0 } else { 40.0 };
                if i.key_pressed(egui::Key::ArrowUp) {
                    scroll_lines(engine, -1);
                }
                if i.key_pressed(egui::Key::ArrowDown) {
                    scroll_lines(engine, 1);
                }
                if i.key_pressed(egui::Key::ArrowLeft) {
                    engine.requested_scroll_x = Some((engine.current_scroll_x - h_step).max(0.0));
                }
                if i.key_pressed(egui::Key::ArrowRight) {
                    engine.requested_scroll_x = Some(engine.current_scroll_x + h_step);
                }
                // PageUp / PageDown: screen-based paging
                if i.key_pressed(egui::Key::PageUp) {
                    scroll_pages(engine, -1);
                }
                if i.key_pressed(egui::Key::PageDown) {
                    scroll_pages(engine, 1);
                }
            });
        }
    });

    ui.separator();

    // If Hex streaming mode is active, render the binary hex stream (the results pane
    // lists line hits: in HEX view it only says so)
    if engine.view_mode == crate::tail_engine::ViewMode::Hex {
        if pane_visible {
            render_search_pane(
                ui,
                engine,
                theme,
                lang,
                font_size,
                level_colors,
                search_view,
            );
        }
        render_hex_stream(ui, engine, theme, lang, font_size);
        return;
    }
    if engine.view_mode == crate::tail_engine::ViewMode::Asm {
        if pane_visible {
            render_search_pane(
                ui,
                engine,
                theme,
                lang,
                font_size,
                level_colors,
                search_view,
            );
        }
        let keys = is_focused && !ui.ctx().egui_wants_keyboard_input();
        render_asm_stream(ui, engine, theme, lang, font_size, keys);
        return;
    }

    // Markdown mode renders the formatted document; with an active search it falls back to
    // the source lines so hits get the same marker column and row highlight as text mode.
    let search_active = !engine.last_searched_query.is_empty();
    if engine.view_mode == crate::tail_engine::ViewMode::Markdown {
        if !search_active {
            render_markdown_stream(ui, engine, theme, lang, markdown_caches);
            return;
        }
        ui.label(
            RichText::new(format!("📝 {}", t(lang, "md_search_source")))
                .monospace()
                .size(11.0)
                .color(theme.warn_color()),
        );
    }

    // Quick Filter Row directly above log buffer
    ui.horizontal(|ui| {
        // In the context view the filters are suspended: their fields are drawn dimmed
        // (editing one still ends the context view and applies the new filter).
        let context_line = engine.context_line();
        if context_line.is_some() {
            ui.multiply_opacity(0.45);
        }
        let include_label = ui.label(
            RichText::new(format!("⚡ {}:", t(lang, "filter_include")))
                .monospace()
                .size(11.0)
                .color(theme.accent_color()),
        );
        if let Some(line) = context_line {
            include_label.on_hover_text(
                t(lang, "context_banner").replace("{line}", &(line + 1).to_string()),
            );
        }
        expr_mode_toggle(ui, engine, theme, lang);
        if engine.filter_expr_mode() {
            render_expr_field(ui, engine, theme, lang, 260.0);
        } else {
            let mut inc = engine.include_filter().to_string();
            if ui
                .add(
                    egui::TextEdit::singleline(&mut inc)
                        .hint_text("ERROR|CRITICAL|Exception...")
                        .desired_width(180.0),
                )
                .changed()
            {
                engine.set_include_filter(&inc);
            }
            if !engine.include_filter().is_empty()
                && ui
                    .button("✖")
                    .on_hover_text(t(lang, "clear_filter"))
                    .clicked()
            {
                engine.set_include_filter("");
            }
            extra_terms_controls(ui, engine, theme, lang, TermSide::Include, preset_events);
        }

        ui.separator();

        ui.label(
            RichText::new(format!("🚫 {}:", t(lang, "filter_exclude")))
                .monospace()
                .size(11.0)
                .color(theme.warn_color()),
        );
        let mut exc = engine.exclude_filter().to_string();
        if ui
            .add(
                egui::TextEdit::singleline(&mut exc)
                    .hint_text("healthcheck|ping|DEBUG...")
                    .desired_width(180.0),
            )
            .changed()
        {
            engine.set_exclude_filter(&exc);
        }
        if !engine.exclude_filter().is_empty()
            && ui
                .button("✖")
                .on_hover_text(t(lang, "clear_filter"))
                .clicked()
        {
            engine.set_exclude_filter("");
        }
        extra_terms_controls(ui, engine, theme, lang, TermSide::Exclude, preset_events);

        ui.separator();

        render_timeline_toggles(ui, engine, theme, lang, search_view);
        render_out_of_order_chip(ui, engine, theme, lang);
        render_pattern_chip(ui, engine, theme, lang);

        ui.separator();

        // Match Case (Aa) toggle
        let case_text = if engine.filter_case_sensitive {
            RichText::new("Aa").strong().color(theme.accent_color())
        } else {
            RichText::new("Aa").color(theme.text_dim())
        };
        if ui
            .button(case_text)
            .on_hover_text(t(lang, "case_sensitive_tip"))
            .clicked()
        {
            engine.filter_case_sensitive = !engine.filter_case_sensitive;
            engine.refresh_filters();
        }

        // Regex (.*) toggle
        let regex_text = if engine.filter_is_regex {
            RichText::new(".*").strong().color(theme.accent_color())
        } else {
            RichText::new(".*").color(theme.text_dim())
        };
        if ui
            .button(regex_text)
            .on_hover_text(t(lang, "tip_regex_checkbox"))
            .clicked()
        {
            engine.filter_is_regex = !engine.filter_is_regex;
            engine.refresh_filters();
        }

        ui.separator();

        // Minimum log level selector (third filter stage) and the unknown-level toggle
        let level_active = engine.min_level != LogLevel::Unknown;
        let level_text = if level_active {
            RichText::new(format!("≥ {}", engine.min_level.name()))
                .monospace()
                .size(11.0)
                .strong()
                .color(theme.level_color(engine.min_level))
        } else {
            RichText::new(t(lang, "min_level_off"))
                .monospace()
                .size(11.0)
                .color(theme.text_dim())
        };
        let mut new_level: Option<LogLevel> = None;
        // The stream's own level window: `Some(None)` goes back to the setting.
        let mut new_window: Option<Option<usize>> = None;
        let window = engine.level_window();
        let overridden = engine.level_override().is_some();
        let draft_id = egui::Id::unique("level_bytes").with(&engine.path);
        egui::ComboBox::from_id_salt(egui::Id::unique("min_level").with(&engine.path))
            .selected_text(level_text)
            .width(110.0)
            // The window field takes clicks: a level closes the menu, as before.
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .show_ui(ui, |ui| {
                if ui
                    .selectable_label(!level_active, t(lang, "min_level_off"))
                    .clicked()
                {
                    new_level = Some(LogLevel::Unknown);
                    ui.close();
                }
                for level in LogLevel::ALL {
                    let label = RichText::new(format!("≥ {}", level.name()))
                        .monospace()
                        .color(theme.level_color(level));
                    if ui
                        .selectable_label(engine.min_level == level, label)
                        .clicked()
                    {
                        new_level = Some(level);
                        ui.close();
                    }
                }
                ui.separator();
                ui.horizontal(|ui| {
                    ui.label(RichText::new(t(lang, "level_bytes_stream")).monospace());
                    let mut bytes = ui.data(|d| d.get_temp::<usize>(draft_id)).unwrap_or(window);
                    let r = ui
                        .add(
                            egui::DragValue::new(&mut bytes)
                                .range(crate::settings_model::LEVEL_DETECT_BYTES)
                                .suffix(" B")
                                // Typed text applies on Enter, not per key.
                                .update_while_editing(false),
                        )
                        .on_hover_text(t(lang, "level_detect_bytes_tip"));
                    // Applied once the drag is over: each value detects every line again.
                    if r.dragged() {
                        ui.data_mut(|d| d.insert_temp(draft_id, bytes));
                    } else if r.drag_stopped() || r.changed() {
                        ui.data_mut(|d| d.remove::<usize>(draft_id));
                        new_window = Some(Some(bytes));
                    }
                    if overridden
                        && ui
                            .small_button("↺")
                            .on_hover_text(t(lang, "level_bytes_reset"))
                            .clicked()
                    {
                        new_window = Some(None);
                    }
                });
            })
            .response
            .on_hover_text(t(lang, "min_level_tip"));
        if let Some(level) = new_level {
            engine.set_min_level(level);
        }
        if let Some(bytes) = new_window {
            engine.set_level_override(bytes);
        }
        if engine.min_level > LogLevel::Trace {
            let unknown_text = if engine.show_unknown_levels {
                RichText::new("?").strong().color(theme.accent_color())
            } else {
                RichText::new("?").color(theme.text_dim())
            };
            if ui
                .button(unknown_text)
                .on_hover_text(t(lang, "show_unknown_levels_tip"))
                .clicked()
            {
                let show = !engine.show_unknown_levels;
                engine.set_show_unknown_levels(show);
            }
        }

        // Lines hidden by hand: how many, and the list of ranges to show again.
        if !engine.hidden_ranges().is_empty() {
            ui.separator();
            render_hidden_menu(ui, engine, theme, lang);
        }

        ui.separator();

        render_presets_menu(ui, engine, filter_presets, preset_events, theme, lang);
        render_global_filter_badge(ui, engine, theme, lang);
    });
    render_preset_save_dialog(ui.ctx(), engine, filter_presets, preset_events, theme, lang);

    ui.separator();

    // Kept searches: a chip per search with its count; a click walks only that one (again:
    // all of them), ✕ forgets it.
    if !engine.named.is_empty() {
        let mut remove = None;
        let mut focus = None;
        ui.horizontal_wrapped(|ui| {
            ui.label(
                RichText::new(format!("📌 {}:", t(lang, "named_searches")))
                    .monospace()
                    .size(11.0)
                    .color(theme.text_dim()),
            )
            .on_hover_text(t(lang, "named_searches_tip"));
            for (i, n) in engine.named.list.iter().enumerate() {
                let (fg, bg) = theme.label_style(n.color);
                let count = if n.running() {
                    format!("{}…", n.total())
                } else {
                    n.total().to_string()
                };
                let mark = if engine.named.focus == Some(i) {
                    "◉"
                } else {
                    ""
                };
                let chip = ui.add(
                    egui::Button::new(
                        RichText::new(format!(" {mark}{} ({count}) ", n.query))
                            .monospace()
                            .size(11.0)
                            .color(fg),
                    )
                    .fill(bg),
                );
                if chip.on_hover_text(t(lang, "named_chip_tip")).clicked() {
                    focus = Some(i);
                }
                if ui
                    .small_button("✕")
                    .on_hover_text(t(lang, "named_remove_tip"))
                    .clicked()
                {
                    remove = Some(i);
                }
            }
        });
        if let Some(i) = focus {
            engine.named.toggle_focus(i);
        }
        if let Some(i) = remove {
            engine.remove_named(i);
            ui.ctx().request_repaint();
        }
        ui.separator();
    }

    // Quick colour labels strip: one chip per label with a remove button.
    if !quick_labels.is_empty() {
        let mut remove = None;
        ui.horizontal_wrapped(|ui| {
            ui.label(
                RichText::new(format!("🏷 {}:", t(lang, "quick_labels")))
                    .monospace()
                    .size(11.0)
                    .color(theme.text_dim()),
            );
            for (i, label) in quick_labels.iter().enumerate() {
                let (fg, bg) = theme.label_style(label.color);
                ui.label(
                    RichText::new(format!(" {} {} ", label.color, label.text))
                        .monospace()
                        .size(11.0)
                        .color(fg)
                        .background_color(bg),
                );
                if ui
                    .small_button("✕")
                    .on_hover_text(t(lang, "tip_remove_label"))
                    .clicked()
                {
                    remove = Some(i);
                }
            }
        });
        if let Some(i) = remove {
            quick_labels.remove(i);
            *labels_changed = true;
            ui.ctx().request_repaint();
        }
        ui.separator();
    }

    // Show in context: the banner that says the filters are suspended, and the way back
    // (its button, Esc while the rows have the keyboard, or CTRL + K).
    if let Some(line) = engine.context_line() {
        let mut back = false;
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format!(
                    "◆ {}",
                    t(lang, "context_banner").replace("{line}", &(line + 1).to_string())
                ))
                .monospace()
                .color(theme.warn_color()),
            );
            back = ui
                .button(RichText::new(t(lang, "context_back")).monospace())
                .on_hover_text(t(lang, "context_back_tip"))
                .clicked();
        });
        if is_focused
            && ui.memory(|m| m.focused().is_none())
            && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
        {
            back = true;
        }
        if back {
            engine.leave_context();
        }
    }

    if engine.timeline_open {
        render_timeline(ui, engine, theme, lang, search_view);
    }

    // Search results pane: a resizable region at the bottom of the stream's panel, laid
    // out before the rows so they take what is left. A committed hit becomes the current
    // match and the main view centres it, exactly like F3.
    if pane_visible {
        let committed = render_search_pane(
            ui,
            engine,
            theme,
            lang,
            font_size,
            level_colors,
            search_view,
        );
        if let Some(target) = committed.and_then(|hit| engine.select_match(hit)) {
            scroll_to_target(engine, target);
            push_search_history(search_history, search_query);
            ui.ctx().request_repaint();
        }
    }

    // Groups arrived or changed under the view: back to the line that was at the top.
    if let Some(row) = engine.pending_top_row.take() {
        if wrap_view(engine) {
            engine.wrap_anchor = WrapAnchor { row, within: 0.0 };
        } else {
            engine.requested_scroll_y = Some(row as f32 * row_height);
        }
    }

    let visible_lines = engine.visible_line_count();
    if visible_lines == 0 {
        // While the index or the filter is still being built on the worker, "empty" and
        // "nothing matches" would both be premature: say what is running instead.
        let building = engine
            .scan_progress()
            .map(|(kind, _, _)| kind)
            .filter(|kind| {
                matches!(
                    kind,
                    crate::scan_job::ScanKind::Index | crate::scan_job::ScanKind::Filter
                )
            });
        let empty_msg = if let Some(kind) = building {
            format!("⏳ {}...", t(lang, scan_kind_key(kind)))
        } else if engine.total_lines() == 0 {
            t(lang, "file_empty").to_string()
        } else {
            t(lang, "no_matching_lines").to_string()
        };
        ui.centered_and_justified(|ui| {
            ui.label(RichText::new(empty_msg).monospace().color(theme.text_dim()));
        });
        return;
    }

    let has_search = !engine.last_searched_query.is_empty();
    // The marker column appears when there is anything to mark: search hits or bookmarks.
    let show_markers = has_search || engine.has_bookmarks() || engine.context_line().is_some();
    let time_delta = time_delta_column(ui, engine, time_delta_gap_ms);

    // Overview strip beside the scroll bar: the right edge of the rows area, when the
    // setting is on and there is anything to mark.
    // Clipped to what is on screen: a stream bar wider than the panel widens the ui
    // beyond its right edge, and the strip must stay visible.
    let area = ui.available_rect_before_wrap().intersect(ui.clip_rect());
    let strip_marks = if search_view.overview_strip {
        overview_marks(ui, engine, area.height())
            .filter(|marks| !marks.is_empty() || engine.current_search_line().is_some())
    } else {
        None
    };
    let rows_rect = if strip_marks.is_some() {
        area.with_max_x(area.max.x - crate::ui::overview_strip::STRIP_WIDTH)
    } else {
        area
    };

    let (row_click, toggle_json, tool_run) = ui
        .scope_builder(egui::UiBuilder::new().max_rect(rows_rect), |ui| {
            render_rows(
                ui,
                engine,
                theme,
                lang,
                font_size,
                row_height,
                engine.show_line_numbers,
                time_delta,
                show_markers,
                level_colors,
                has_search,
                external_tools,
            )
        })
        .inner;
    // The line at the top, which a change of the groups keeps in place.
    engine.view_top_line = engine.get_actual_line_idx(top_row(engine));

    if let Some(marks) = strip_marks {
        let strip_rect =
            egui::Rect::from_min_max(egui::pos2(rows_rect.max.x, area.min.y), area.max);
        let per_row = if engine.wraps_rows() {
            engine.wrap_avg_row_height.max(1.0)
        } else {
            row_height
        };
        let viewport = crate::ui::overview_strip::Viewport {
            top_row: top_row(engine),
            rows_on_screen: (rows_rect.height() / per_row).ceil() as usize,
        };
        if let Some(row) =
            crate::ui::overview_strip::paint(ui, strip_rect, engine, &marks, viewport, theme, lang)
        {
            if let Some(line) = engine.get_actual_line_idx(row) {
                scroll_to_target(engine, line);
                ui.ctx().request_repaint();
            }
        }
    }

    if let Some((tool_idx, row)) = tool_run {
        if let Some(tool) = external_tools.get(tool_idx) {
            run_tool_on_row(engine, tool, tool_runner, row, lang);
        }
    }

    if let Some((idx, mods)) = row_click {
        if mods.shift || mods.ctrl || mods.command {
            engine.char_selection = None;
        }
        if mods.shift {
            engine.extend_selection_to(idx);
        } else if mods.ctrl || mods.command {
            engine.toggle_row(idx);
        } else {
            engine.select_row(idx);
        }
        ui.ctx().request_repaint();
    }

    if let Some((idx, was_expanded)) = toggle_json {
        if was_expanded {
            engine.expanded_json_lines.remove(&idx);
        } else {
            engine.expanded_json_lines.insert(idx);
        }
    }
}

/// Label of a time display in the stream bar and its menu.
fn time_display_label(lang: Language, display: crate::timestamp::TimeDisplay) -> String {
    use crate::timestamp::TimeDisplay;
    match display {
        TimeDisplay::Written => t(lang, "time_display_written").to_string(),
        TimeDisplay::Utc => "UTC".to_string(),
        TimeDisplay::Local => t(lang, "time_display_local").to_string(),
        TimeDisplay::Offset(m) => format!("UTC{}", crate::timestamp::format_offset(m)),
    }
}

/// The time display menu of the stream bar: the leading timestamp of each row as
/// written, in UTC, in local time or at a fixed offset, and what a timestamp without a
/// zone means (the source zone).
fn render_time_display_menu(
    ui: &mut Ui,
    engine: &mut TailEngine,
    theme: &CyberTheme,
    lang: Language,
) {
    use crate::timestamp::{format_offset, parse_offset, SourceZone, TimeDisplay};
    engine.refresh_time_zone_sample();
    let display = engine.time_display();
    let source = engine.effective_source_zone();
    let color = if display == TimeDisplay::Written {
        theme.text_dim()
    } else {
        theme.accent_color()
    };
    let draft_id = egui::Id::unique("time_display_offset").with(&engine.path);
    ui.menu_button(
        RichText::new(format!("🌐 {}", time_display_label(lang, display)))
            .monospace()
            .size(11.0)
            .color(color),
        |ui| {
            ui.set_min_width(220.0);
            ui.label(
                RichText::new(t(lang, "time_display_title"))
                    .monospace()
                    .small()
                    .color(theme.text_dim()),
            );
            for choice in [TimeDisplay::Written, TimeDisplay::Utc, TimeDisplay::Local] {
                if ui
                    .selectable_label(display == choice, time_display_label(lang, choice))
                    .clicked()
                {
                    engine.set_time_display(choice);
                    ui.close();
                }
            }
            // A fixed offset, typed as +02:00.
            let mut draft: String =
                ui.data(|d| d.get_temp(draft_id))
                    .unwrap_or_else(|| match display {
                        TimeDisplay::Offset(m) => format_offset(m),
                        _ => String::new(),
                    });
            ui.horizontal(|ui| {
                let fixed = matches!(display, TimeDisplay::Offset(_));
                ui.label(
                    RichText::new(format!(
                        "{} {}",
                        if fixed { "◉" } else { "○" },
                        t(lang, "time_display_offset")
                    ))
                    .monospace(),
                );
                let field = ui.add(
                    egui::TextEdit::singleline(&mut draft)
                        .hint_text("+02:00")
                        .desired_width(64.0),
                );
                let valid = parse_offset(&draft);
                let apply = ui
                    .add_enabled(valid.is_some(), egui::Button::new("✔"))
                    .on_hover_text(t(lang, "session_ok"))
                    .on_disabled_hover_text(t(lang, "time_display_offset_tip"));
                let enter = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if let Some(m) = valid.filter(|_| apply.clicked() || enter) {
                    engine.set_time_display(TimeDisplay::Offset(m));
                    ui.close();
                }
            });
            ui.data_mut(|d| d.insert_temp(draft_id, draft));
            ui.separator();
            ui.label(
                RichText::new(t(lang, "time_source_title"))
                    .monospace()
                    .small()
                    .color(theme.text_dim()),
            )
            .on_hover_text(t(lang, "time_source_tip"));
            let mut source_choice = |ui: &mut Ui, zone: SourceZone, label: String| {
                if ui.selectable_label(source == zone, label).clicked() {
                    engine.set_time_source_zone(zone);
                    ui.close();
                }
            };
            source_choice(
                ui,
                SourceZone::Local,
                t(lang, "time_display_local").to_string(),
            );
            source_choice(ui, SourceZone::Utc, "UTC".to_string());
            if let SourceZone::Offset(m) = source {
                source_choice(ui, source, format!("UTC{}", format_offset(m)));
            }
            if let Some(m) = parse_offset(
                &ui.data(|d| d.get_temp::<String>(draft_id))
                    .unwrap_or_default(),
            ) {
                if source != SourceZone::Offset(m) {
                    source_choice(
                        ui,
                        SourceZone::Offset(m),
                        format!("UTC{}", format_offset(m)),
                    );
                }
            }
            ui.separator();
            ui.label(
                RichText::new(t(lang, "time_display_note"))
                    .monospace()
                    .small()
                    .color(theme.text_dim()),
            );
        },
    )
    .response
    .on_hover_text(t(lang, "time_display_tip"));
}

/// The time delta column for this frame: `Some(gap_ms)` when the stream shows it. While
/// the column or a selection's elapsed time needs the stream timed, asks for it - never on
/// the UI thread for a large file, which a background scan times - and repaints until done.
fn time_delta_column(ui: &Ui, engine: &mut TailEngine, gap_ms: u64) -> Option<u64> {
    let show = engine.show_time_delta;
    let multi_select = engine.selection_all || engine.selection.len() >= 2;
    if (show || multi_select) && !engine.timestamps_complete() && !timestamps_unreadable(engine) {
        engine.want_timestamps();
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(100));
    }
    (show && engine.timestamps_usable()).then_some(gap_ms)
}

/// Whether enough of the stream has been timed to tell that we cannot read its times:
/// the same coverage rule as `timestamps_usable`, so a log of stack traces (lines that
/// inherit the time of their entry) is readable.
fn timestamps_unreadable(engine: &TailEngine) -> bool {
    engine
        .timestamp_coverage()
        .is_some_and(|coverage| coverage < crate::tail_engine::MIN_TIMESTAMP_RATE)
}

/// Text and colour of a row's time delta cell, `None` when blank (continuation lines, no
/// known time): `…` until the row is timed, `⚓` on the anchor, and the accent colour on
/// a gap of at least `gap_ms` - in previous-row mode only, since large values are the
/// point of an anchor.
fn time_delta_cell(
    engine: &TailEngine,
    row: usize,
    gap_ms: u64,
    theme: &CyberTheme,
) -> Option<(String, Color32)> {
    let dim = theme.text_dim().gamma_multiply(0.8);
    match engine.row_time_delta(row) {
        TimeDelta::Blank => None,
        TimeDelta::Pending => Some(("…".to_string(), dim.gamma_multiply(0.6).into())),
        TimeDelta::Anchor => Some(("⚓".to_string(), theme.accent_color().into())),
        TimeDelta::Millis(millis) => {
            let gap = gap_ms > 0
                && engine.time_anchor().is_none()
                && millis >= i64::try_from(gap_ms).unwrap_or(i64::MAX);
            let color = if gap { theme.accent_color() } else { dim };
            Some((crate::timestamp::format_delta(millis), color.into()))
        }
    }
}

/// The rows of the Text view, wrapped or not.
#[allow(clippy::too_many_arguments)]
fn render_rows(
    ui: &mut Ui,
    engine: &mut TailEngine,
    theme: &CyberTheme,
    lang: Language,
    font_size: f32,
    row_height: f32,
    show_line_numbers: bool,
    time_delta: Option<u64>,
    show_markers: bool,
    level_colors: bool,
    has_search: bool,
    external_tools: &[ExternalTool],
) -> RowInteractions {
    if engine.columns_shown() {
        let layout = ColumnLayout::of(ui, engine, font_size);
        render_field_header(ui, engine, theme, lang, &layout, font_size, row_height);
        // Wrap on: the message column wraps, the other cells stay on the first line.
        if engine.wraps_rows() {
            return render_wrapped_rows(
                ui,
                engine,
                theme,
                lang,
                font_size,
                row_height,
                show_line_numbers,
                time_delta,
                show_markers,
                level_colors,
                has_search,
                external_tools,
                Some(&layout),
            );
        }
        return render_extended_rows(
            ui,
            engine,
            theme,
            lang,
            font_size,
            row_height,
            show_line_numbers,
            time_delta,
            show_markers,
            level_colors,
            has_search,
            external_tools,
            Some(&layout),
        );
    }
    if engine.wraps_rows() {
        render_wrapped_rows(
            ui,
            engine,
            theme,
            lang,
            font_size,
            row_height,
            show_line_numbers,
            time_delta,
            show_markers,
            level_colors,
            has_search,
            external_tools,
            None,
        )
    } else {
        render_extended_rows(
            ui,
            engine,
            theme,
            lang,
            font_size,
            row_height,
            show_line_numbers,
            time_delta,
            show_markers,
            level_colors,
            has_search,
            external_tools,
            None,
        )
    }
}

/// Marks of the overview strip for a strip `height` points tall, from the per-stream cache
/// in egui memory (rebuilt only when its inputs change).
fn overview_marks(
    ui: &Ui,
    engine: &TailEngine,
    height: f32,
) -> Option<crate::ui::overview_strip::Marks> {
    use crate::ui::overview_strip::StripCache;
    let height = height.round().max(0.0) as usize;
    if height == 0 {
        return None;
    }
    let id = egui::Id::unique("overview_cache").with(&engine.path);
    let mut cache: StripCache = ui.data(|d| d.get_temp(id)).unwrap_or_default();
    if let Some(wait) = cache.refresh(engine, height) {
        ui.ctx().request_repaint_after(wait);
    }
    let marks = cache.marks.clone();
    ui.data_mut(|d| d.insert_temp(id, cache));
    Some(marks)
}

/// The search results pane of a stream: a header with the query, the true total, the
/// capped note and the search progress, then the virtualized hit list (see `hit_list`),
/// or a notice in HEX view. Returns the hit committed by a click or `Enter`.
fn render_search_pane(
    ui: &mut Ui,
    engine: &TailEngine,
    theme: &CyberTheme,
    lang: Language,
    font_size: f32,
    level_colors: bool,
    search_view: &mut SearchViewPrefs,
) -> Option<usize> {
    use crate::ui::hit_list::HitList;
    let id = search_pane_id(engine);
    let panel_id = id.with("panel");
    let max_height = (ui.available_height() - MIN_ROWS_HEIGHT).max(MIN_SEARCH_PANE_HEIGHT);
    let height = search_view
        .search_pane_height
        .clamp(MIN_SEARCH_PANE_HEIGHT, max_height);
    // The height is one preference for every stream: hand it to the panel each frame, and
    // take the panel's back while the user drags its edge. egui keys a panel's state (and
    // its resize handle) by the parent's scope id salted with the panel's id.
    let state_id = ui.scope_id().with(panel_id);
    ui.ctx().data_mut(|d| {
        d.insert_persisted(
            state_id,
            egui::containers::panel::PanelState {
                outer_rect: egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(ui.available_width(), height),
                ),
            },
        )
    });
    let mut committed = None;
    let panel = egui::Panel::bottom(panel_id)
        .resizable(true)
        .size_range(MIN_SEARCH_PANE_HEIGHT..=max_height)
        .frame(
            egui::Frame::NONE
                .fill(theme.panel_bg().into())
                .inner_margin(egui::Margin::symmetric(4, 2)),
        )
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!(
                        "☰ {} \"{}\": {}",
                        t(lang, "search_pane_header"),
                        engine.last_searched_query,
                        group_thousands(engine.search_total())
                    ))
                    .monospace()
                    .size(11.0)
                    .color(theme.accent_color()),
                );
                if engine.search_capped() {
                    ui.label(
                        RichText::new(format!("({})", capped_note(lang)))
                            .monospace()
                            .size(11.0)
                            .color(theme.warn_color()),
                    );
                }
                if let Some((crate::scan_job::ScanKind::Search, progress, _)) =
                    engine.scan_progress()
                {
                    ui.label(
                        RichText::new(format!(
                            "⏳ {} {:.0}%",
                            t(lang, "scan_searching"),
                            (progress * 100.0).clamp(0.0, 100.0)
                        ))
                        .monospace()
                        .size(11.0)
                        .color(theme.warn_color()),
                    );
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .small_button("✖")
                        .on_hover_text(t(lang, "tip_search_pane"))
                        .clicked()
                    {
                        search_view.search_pane = false;
                    }
                });
            });
            if engine.view_mode.is_bytes() {
                ui.centered_and_justified(|ui| {
                    ui.label(
                        RichText::new(t(lang, "search_pane_hex"))
                            .monospace()
                            .color(theme.text_dim()),
                    );
                });
                return;
            }
            let output = HitList::new(
                id,
                &engine.search_matches,
                engine.current_match_idx,
                &engine.last_searched_query,
            )
            .matcher(engine.search_matcher().cloned())
            .stream_hits(true)
            .font_size(font_size)
            .level_colors(level_colors)
            .show(ui, engine, theme, lang);
            committed = output.committed;
        });
    let resize = ui.ctx().read_response(state_id.with("__resize"));
    if resize.is_some_and(|r| r.dragged() || r.drag_stopped()) {
        search_view.search_pane_height = panel.response.rect.height();
    }
    committed
}

/// Text view in extend mode: every row has the same height, so the scroll offset maps to
/// a line index arithmetically and `show_rows` lays out only the visible range.
#[allow(clippy::too_many_arguments)]
fn render_extended_rows(
    ui: &mut Ui,
    engine: &mut TailEngine,
    theme: &CyberTheme,
    lang: Language,
    font_size: f32,
    row_height: f32,
    show_line_numbers: bool,
    time_delta: Option<u64>,
    show_markers: bool,
    level_colors: bool,
    has_search: bool,
    external_tools: &[ExternalTool],
    columns: Option<&ColumnLayout>,
) -> RowInteractions {
    // Where the pieces of a stream with rotations start, marked above their first row.
    let pieces = engine.rotation_pieces();
    let mut toggle_json = None;
    let mut json_fold: Option<(usize, crate::json_tree::Fold)> = None;
    let mut row_click: Option<(usize, egui::Modifiers)> = None;
    let mut tool_run: Option<(usize, usize)> = None;
    let mut picks = RowMenuPicks::default();
    let mut badge_toggle: Option<usize> = None;
    let mut token_pick: Option<Option<String>> = None;
    let mut char_pick: Option<CharPick> = None;
    let mut clear_scroll_to_line = false;
    let mut max_row_natural_width = 0.0_f32;
    // Where the first field column starts in a row, for the column header: the widest
    // prefix (marker, number, delta, `×N` badge) of this frame's rows. Every row starts its
    // cells at the widest prefix of the previous frame, so the columns stay aligned.
    let mut cells_x: Option<f32> = None;
    let aligned_x: f32 = columns
        .and_then(|_| ui.data(|d| d.get_temp(field_header_id(engine).with("cells_x"))))
        .unwrap_or(0.0);
    let visible_lines = engine.visible_line_count();
    let font_id = egui::FontId::monospace(font_size);
    let char_w = ui.ctx().fonts_mut(|f| f.glyph_width(&font_id, '0'));
    let delta_w = char_w * TIME_DELTA_CHARS;
    let span_rules = engine.has_span_rules();
    let scroll_content_width = engine.max_detected_width.max(HORIZONTAL_SCROLL_EXTENT);
    let mut scroll_area = ScrollArea::both()
        .auto_shrink([false, false])
        .stick_to_bottom(engine.follow_tail);

    if let Some(x) = engine.requested_scroll_x.take() {
        scroll_area = scroll_area.horizontal_scroll_offset(x);
    }
    if let Some(y) = engine.requested_scroll_y.take() {
        scroll_area = scroll_area.vertical_scroll_offset(y);
    }

    ui.spacing_mut().item_spacing.y = 0.0;
    let scroll_output = scroll_area.show_rows(ui, row_height, visible_lines, |ui, row_range| {
        ui.set_min_width(scroll_content_width);
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
        ui.spacing_mut().item_spacing.y = 0.0;
        for row_idx in row_range {
            let actual_line_idx = match engine.get_actual_line_idx(row_idx) {
                Some(idx) => idx,
                None => continue,
            };

            if let Some(row) = engine.get_row(actual_line_idx) {
                let raw_line: &str = &row.line;
                let row_fields = columns.and_then(|_| engine.row_fields(actual_line_idx, raw_line));
                // The column view has its own cells: no JSON expander there.
                let is_json = columns.is_none() && TailEngine::is_json_line(raw_line);
                let is_expanded = engine.expanded_json_lines.contains(&actual_line_idx);
                // A collapsed row is marked for the lines it hides too.
                let (matches_search, is_active_search, is_bookmarked) =
                    engine.row_marks(row_idx, actual_line_idx, has_search);
                // A row a multi-line hit continues on: bracket marker, lighter tints.
                let continues = matches_search && engine.search_hit_continues(actual_line_idx);
                let collapsed = engine.collapsed_row(row_idx);
                let mut badge_rect: Option<egui::Rect> = None;
                // User rules first; the level palette only colours rows no rule matched.
                // Span rules (captures-only, quick labels, ANSI colours) only run when one
                // exists, and never on search hits, which keep their own colours.
                let spans =
                    if (span_rules || !row.ansi.is_empty()) && !matches_search && !is_active_search
                    {
                        Some(engine.match_row_spans(&row))
                    } else {
                        None
                    };
                let highlight = match &spans {
                    Some(s) => s
                        .rest
                        .or_else(|| level_fallback(engine, theme, level_colors, actual_line_idx)),
                    None => row_highlight(engine, theme, level_colors, actual_line_idx, raw_line),
                };
                // A context line around the filter matches is drawn dimmed.
                let dim_row = engine.is_context_row(actual_line_idx);
                let highlight = highlight.map(|h| if dim_row { dim_style(h) } else { h });
                // Raw mode draws ESC as ␛, with the spans moved past the wider glyphs.
                let (shown, spans) = row.display(spans);
                // The leading timestamp in the stream's time display (the tooltip keeps
                // the text as written).
                let (shown, spans, time_original) = display_row_time(engine, shown, spans);
                let is_selected = engine.is_selected(actual_line_idx);
                // The row's own bookmark, else one of the lines its closed group hides.
                let bookmark = BookmarkMark::of_row(engine, row_idx, actual_line_idx);
                let mut marker_rect = egui::Rect::NOTHING;

                // Background painted after layout, behind the row (see SearchRowMark)
                let row_bg = ui.painter().add(egui::Shape::Noop);
                // The row's text and where it was drawn: its galley is laid out again
                // (from egui's cache) only to outline a token or to pick one.
                let mut label: Option<(WidgetText, egui::Pos2)> = None;
                // In the column view: the cells as drawn, for a character selection.
                let mut cell_galleys: Vec<CellGalley> = Vec::new();
                // Kept only when it will be used: an outlined token, a converted
                // timestamp (its tooltip), or a click this frame (a token pick).
                let keep_label = engine.selection_token().is_some()
                    || time_original.is_some()
                    || ui.input(|i| i.pointer.any_click() || i.pointer.primary_down())
                    || engine
                        .char_selection
                        .as_ref()
                        .is_some_and(|sel| sel.line == actual_line_idx);
                let row_resp = ui
                    .horizontal(|ui| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        ui.set_min_height(row_height);
                        ui.set_max_height(row_height);

                        // Search marker column: ▶ current hit, ● other hits, blank otherwise
                        if show_markers {
                            marker_rect = search_marker_label(
                                ui,
                                theme,
                                font_size,
                                matches_search,
                                is_active_search,
                                bookmark,
                                engine.context_line() == Some(actual_line_idx),
                                continues,
                            );
                        }

                        // A merged view: the row's source chip, its name in the tooltip.
                        if let Some((src, name)) = merged_source(engine, actual_line_idx) {
                            ui.label(
                                RichText::new("▌")
                                    .monospace()
                                    .strong()
                                    .size(font_size)
                                    .color(merged_source_color(src)),
                            )
                            .on_hover_text(name);
                        }

                        // A timestamp earlier than the line above's: `↶` and the jump.
                        if let Some(jump) = out_of_order_mark(engine, actual_line_idx) {
                            ui.label(
                                RichText::new("↶")
                                    .monospace()
                                    .strong()
                                    .size(font_size)
                                    .color(theme.warn_color()),
                            )
                            .on_hover_text(
                                t(lang, "ooo_jump")
                                    .replace("{0}", &crate::timestamp::format_jump(jump)),
                            );
                        }

                        // Line number
                        if show_line_numbers {
                            let line_num_str =
                                format!("{:>6} │", engine.shown_line_number(actual_line_idx));
                            let num_color = if is_active_search {
                                theme.accent_color()
                            } else {
                                theme.text_dim().gamma_multiply(0.6)
                            };
                            ui.label(
                                RichText::new(line_num_str)
                                    .monospace()
                                    .strong()
                                    .size(font_size)
                                    .color(num_color),
                            );
                        }

                        // Time delta, right-aligned in a fixed-width cell
                        if let Some(gap_ms) = time_delta {
                            let (cell, _) = ui.allocate_exact_size(
                                egui::vec2(delta_w, row_height),
                                egui::Sense::hover(),
                            );
                            if let Some((text, color)) =
                                time_delta_cell(engine, row_idx, gap_ms, theme)
                            {
                                ui.painter().text(
                                    egui::pos2(cell.right() - char_w, cell.center().y),
                                    egui::Align2::RIGHT_CENTER,
                                    text,
                                    font_id.clone(),
                                    color,
                                );
                            }
                        }

                        // `×N` badge of a group's first row (its click target is
                        // registered after the row's, so it wins the click).
                        if let Some(c) = collapsed {
                            badge_rect =
                                Some(ui.label(collapse_badge_text(c, theme, font_size)).rect);
                        }

                        if let Some(layout) = columns {
                            let here = ui.cursor().left() - ui.max_rect().left();
                            cells_x = Some(cells_x.map_or(here, |x| x.max(here)));
                            if aligned_x > here {
                                ui.add_space(aligned_x - here);
                            }
                            // A matching row is marked in its marker column and its
                            // hits tinted in the cells; the current hit keeps its row.
                            let (text, bg) = if is_active_search {
                                (Color32::BLACK, Some(SEARCH_ACTIVE_BG))
                            } else if let Some(hl) = highlight {
                                (
                                    hl.fg.into(),
                                    (hl.bg != Rgba::TRANSPARENT).then_some(hl.bg.into()),
                                )
                            } else if dim_row {
                                (theme.text_dim().into(), None)
                            } else {
                                (theme.text_primary().into(), None)
                            };
                            let style = CellStyle {
                                font_id: &font_id,
                                row_height,
                                text,
                                bg,
                                // Level colours only where nothing else colours the row.
                                level_colors: level_colors && bg.is_none() && highlight.is_none(),
                            };
                            let spans_of = |text: &str| {
                                cell_spans_with(
                                    engine.match_highlight_spans(text).spans,
                                    text,
                                    engine.search_matcher(),
                                )
                            };
                            cell_galleys = draw_field_cells(
                                ui,
                                layout,
                                row_fields.as_deref(),
                                raw_line,
                                &style,
                                theme,
                                &spans_of,
                            );
                            return;
                        }

                        // JSON toggle button
                        if is_json {
                            let btn_label = if is_expanded { "[-] JSON" } else { "[+] JSON" };
                            let tooltip = if is_expanded {
                                t(lang, "json_collapse")
                            } else {
                                t(lang, "json_expand")
                            };
                            let btn = ui
                                .button(
                                    RichText::new(btn_label)
                                        .monospace()
                                        .size((font_size - 2.0).max(9.0))
                                        .color(theme.secondary_accent()),
                                )
                                .on_hover_text(tooltip);
                            if btn.clicked() {
                                toggle_json = Some((actual_line_idx, is_expanded));
                            }
                        }

                        // Content text: per-span formats when a captures-only rule or a
                        // quick label painted something, the plain label otherwise.
                        if let Some(spans) = spans.as_ref().filter(|s| !s.spans.is_empty()) {
                            let plain = if dim_row {
                                theme.text_dim()
                            } else {
                                theme.text_primary()
                            };
                            let base = egui::TextFormat {
                                font_id: font_id.clone(),
                                color: highlight.map(|h| h.fg).unwrap_or(plain).into(),
                                background: highlight.map_or(Color32::TRANSPARENT, |h| h.bg.into()),
                                italics: highlight.map(|h| h.italic).unwrap_or(false),
                                ..Default::default()
                            };
                            let mut job = span_layout_job(
                                &shown,
                                &font_id,
                                base.clone(),
                                &spans.spans,
                                theme,
                            );
                            if dim_row {
                                dim_spans(&mut job, &base);
                            }
                            let text = WidgetText::from(job);
                            let kept = keep_label.then(|| text.clone());
                            let at = ui
                                .add(egui::Label::new(text).wrap_mode(egui::TextWrapMode::Extend))
                                .rect
                                .min;
                            label = kept.map(|text| (text, at));
                            return;
                        }
                        let mut text = RichText::new(&*shown).monospace().size(font_size);
                        if is_active_search {
                            text = text
                                .color(Color32::BLACK)
                                .background_color(SEARCH_ACTIVE_BG)
                                .strong();
                        } else if matches_search {
                            let bg = if continues {
                                SEARCH_CONT_BG
                            } else {
                                SEARCH_MATCH_BG
                            };
                            text = text.color(Color32::BLACK).background_color(bg);
                        } else if let Some(hl) = highlight {
                            text = text.color(hl.fg).background_color(hl.bg);
                            if hl.bold {
                                text = text.strong();
                            }
                            if hl.italic {
                                text = text.italics();
                            }
                        } else if dim_row {
                            text = text.color(theme.text_dim());
                        } else {
                            text = text.color(theme.text_primary());
                        }
                        let text = WidgetText::from(text);
                        let kept = keep_label.then(|| text.clone());
                        let at = ui
                            .add(egui::Label::new(text).wrap_mode(egui::TextWrapMode::Extend))
                            .rect
                            .min;
                        label = kept.map(|text| (text, at));
                    })
                    .response;
                max_row_natural_width = max_row_natural_width.max(row_resp.rect.width());
                paint_search_row_background(
                    ui,
                    row_bg,
                    row_resp.rect,
                    theme,
                    matches_search,
                    is_active_search,
                    is_selected,
                    is_bookmarked,
                    continues,
                );
                paint_piece_start(ui, &pieces, actual_line_idx, row_resp.rect, theme);

                // Row selection: click, Shift+click (range), Ctrl+click (toggle)
                let click_rect = egui::Rect::from_min_max(
                    egui::pos2(ui.max_rect().left(), row_resp.rect.top()),
                    egui::pos2(
                        ui.max_rect().right().max(row_resp.rect.right()),
                        row_resp.rect.bottom(),
                    ),
                );
                let click = ui.interact(
                    click_rect,
                    ui.scope_id().with(("row_select", actual_line_idx)),
                    egui::Sense::click_and_drag(),
                );
                if click.clicked() {
                    row_click = Some((actual_line_idx, ui.input(|i| i.modifiers)));
                }
                let row_galley = |label: Option<(WidgetText, egui::Pos2)>| {
                    label.map(|(text, at)| {
                        let galley = text.into_galley(
                            ui,
                            Some(egui::TextWrapMode::Extend),
                            f32::INFINITY,
                            egui::FontSelection::Default,
                        );
                        (galley, at)
                    })
                };
                if let Some(token) = engine.selection_token() {
                    if memchr::memmem::find(shown.as_bytes(), token.as_bytes()).is_some() {
                        if let Some((galley, at)) = row_galley(label.clone()) {
                            outline_token(
                                ui.painter(),
                                &galley,
                                at,
                                token,
                                theme.accent_color().into(),
                            );
                        }
                    }
                }
                row_token_clicks(
                    ui,
                    engine,
                    &click,
                    || row_galley(label.clone()),
                    &mut token_pick,
                );
                // Ctrl + click on a source location opens it instead of selecting rows.
                if let Some(loc) = source_link_pick(ui, &click, || row_galley(label.clone())) {
                    picks.source = Some((loc, crate::source_links::Target::Editor));
                    row_click = None;
                }
                let in_cells = !cell_galleys.is_empty();
                if let Some(pick) = row_char_selection(
                    ui,
                    engine.char_selection.as_ref(),
                    &click,
                    actual_line_idx,
                    || {
                        if in_cells {
                            cell_for_selection(
                                ui,
                                &cell_galleys,
                                engine.char_selection.as_ref(),
                                actual_line_idx,
                            )
                        } else {
                            row_galley(label.clone())
                        }
                    },
                ) {
                    // A press on the text selects its row too, as a click does.
                    if click.drag_started() && matches!(pick, CharPick::Set(_)) {
                        row_click = Some((actual_line_idx, egui::Modifiers::NONE));
                    }
                    char_pick = Some(pick);
                }
                if let Some(sel) = engine
                    .char_selection
                    .as_ref()
                    .filter(|sel| sel.line == actual_line_idx)
                {
                    let drawn = if in_cells {
                        cell_galleys
                            .iter()
                            .find(|(g, _, _)| g.text() == sel.text)
                            .map(|(g, pos, _)| (g.clone(), *pos))
                    } else {
                        row_galley(label.clone())
                    };
                    if let Some((galley, at)) = drawn {
                        paint_char_selection(
                            ui.painter(),
                            &galley,
                            at,
                            sel,
                            ui.visuals().selection.bg_fill.gamma_multiply(0.55),
                            theme.text_primary().into(),
                        );
                    }
                }
                row_context_menu(
                    &click,
                    engine,
                    actual_line_idx,
                    lang,
                    time_delta.map(|_| engine.time_anchor()),
                    external_tools,
                    &mut tool_run,
                    engine.is_filter_active(),
                    engine.is_bookmarked(actual_line_idx),
                    &mut picks,
                );
                if let Some((start, end, original)) = &time_original {
                    if click.hovered() {
                        if let Some((galley, at)) = row_galley(label.clone()) {
                            let rect = text_range_rect(&galley, at, *start, *end);
                            if ui.rect_contains_pointer(rect) {
                                click.clone().on_hover_text(original);
                            }
                        }
                    }
                }
                note_tooltip(ui, engine, actual_line_idx, marker_rect, click);
                if let (Some(rect), Some(c)) = (badge_rect, collapsed) {
                    let badge = ui
                        .interact(
                            rect,
                            ui.scope_id().with(("collapse_badge", actual_line_idx)),
                            egui::Sense::click(),
                        )
                        .on_hover_text(collapse_badge_tip(engine, c, lang));
                    if badge.clicked() {
                        badge_toggle = Some(row_idx);
                    }
                }

                if let Some(gap) = engine.context_gap_above_row(row_idx) {
                    context_separator(
                        ui,
                        click_rect.x_range(),
                        click_rect.top(),
                        gap,
                        actual_line_idx,
                        theme,
                        lang,
                    );
                }

                if is_active_search && engine.scroll_to_line == Some(actual_line_idx) {
                    row_resp.scroll_to_me(Some(egui::Align::Center));
                    clear_scroll_to_line = true;
                }

                // The expanded JSON payload as a foldable tree.
                if is_json && is_expanded {
                    let tree = engine.json_tree(actual_line_idx, raw_line);
                    let open = engine.json_open_nodes(actual_line_idx, &tree);
                    let block = crate::ui::json_view::layout(
                        ui.ctx(),
                        theme,
                        lang,
                        &tree,
                        &open,
                        &egui::FontId::monospace(11.0),
                    );
                    egui::Frame::NONE
                        .fill(Color32::from(theme.panel_bg()).linear_multiply(1.3))
                        .stroke(Stroke::new(
                            1.0_f32,
                            theme.border_color().gamma_multiply(0.4),
                        ))
                        .inner_margin(egui::Margin::same(6))
                        .show(ui, |ui| {
                            let size = egui::vec2(ui.available_width(), block.galley.size().y);
                            let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
                            ui.painter().with_clip_rect(rect).galley(
                                rect.min,
                                block.galley.clone(),
                                theme.text_primary().into(),
                            );
                            if let Some(fold) = crate::ui::json_view::interact(
                                ui,
                                rect,
                                &block,
                                &tree,
                                actual_line_idx,
                                lang,
                            ) {
                                json_fold = Some((actual_line_idx, fold));
                            }
                        });
                }
            }
        }
    });
    if clear_scroll_to_line {
        engine.scroll_to_line = None;
    }
    apply_json_fold(engine, json_fold, lang);
    if let Some(token) = token_pick {
        engine.toggle_selection_token(token.as_deref());
    }
    match char_pick {
        Some(CharPick::Set(sel)) => engine.char_selection = Some(sel),
        Some(CharPick::Clear) => engine.char_selection = None,
        None => {}
    }
    if let Some(row) = badge_toggle {
        engine.toggle_collapsed_row(row);
    }
    picks.apply(ui, engine);
    if max_row_natural_width > engine.max_detected_width {
        engine.max_detected_width = max_row_natural_width;
    }
    if let Some(x) = cells_x {
        let id = field_header_id(engine).with("cells_x");
        let before: Option<f32> = ui.data(|d| d.get_temp(id));
        if before != Some(x) {
            ui.data_mut(|d| d.insert_temp(id, x));
            // The header drawn this frame used the old position.
            ui.ctx().request_repaint();
        }
    }
    if engine.current_scroll_x != scroll_output.state.clamped_offset().x && columns.is_some() {
        ui.ctx().request_repaint();
    }
    engine.current_scroll_x = scroll_output.state.clamped_offset().x;
    engine.current_scroll_y = scroll_output.state.clamped_offset().y;
    (row_click, toggle_json, tool_run)
}

/// Keys whose value is a log level: the column view colours them by level.
const LEVEL_KEYS: [&str; 6] = [
    "level",
    "lvl",
    "severity",
    "log.level",
    "loglevel",
    "levelname",
];

/// The columns of the column view for this frame: keys in order and widths in points
/// (a character cell of gap included).
struct ColumnLayout {
    keys: Vec<String>,
    widths: Vec<f32>,
    char_w: f32,
    /// The first `pinned` keys are pinned: they stay at the left edge of the view while
    /// the others scroll sideways under them.
    pinned: usize,
}

impl ColumnLayout {
    fn of(ui: &Ui, engine: &TailEngine, font_size: f32) -> Self {
        let font_id = egui::FontId::monospace(font_size);
        let char_w = ui.ctx().fonts_mut(|f| f.glyph_width(&font_id, '0'));
        let (keys, pinned) = engine.drawn_field_columns();
        let widths = keys
            .iter()
            .map(|k| (f32::from(engine.field_width(k)) + 1.0) * char_w)
            .collect();
        Self {
            keys,
            widths,
            char_w,
            pinned,
        }
    }

    /// The width of the pinned columns, at most half of `view` (the columns past it
    /// scroll with the others).
    fn pinned_width(&self, view: f32) -> (usize, f32) {
        let mut n = 0;
        let mut w = 0.0;
        for width in &self.widths[..self.pinned] {
            if n > 0 && w + width > view / 2.0 {
                break;
            }
            w += width;
            n += 1;
        }
        (n, w)
    }
}

/// How far the pinned columns move right to stay at `view_left` once the row's cells,
/// starting at `cells_left`, have scrolled past it.
fn pin_shift(cells_left: f32, view_left: f32) -> f32 {
    (view_left - cells_left).max(0.0)
}

/// The cells of the column view side by side from `origin`, one per width: the header
/// and every row place their columns with this, so they cannot drift apart.
fn cell_rects(origin: egui::Pos2, height: f32, widths: &[f32]) -> Vec<egui::Rect> {
    let mut x = origin.x;
    widths
        .iter()
        .map(|w| {
            let cell = egui::Rect::from_min_size(egui::pos2(x, origin.y), egui::vec2(*w, height));
            x += w;
            cell
        })
        .collect()
}

/// Colours of a row's cells.
struct CellStyle<'a> {
    font_id: &'a egui::FontId,
    row_height: f32,
    text: Color32,
    bg: Option<Color32>,
    level_colors: bool,
}

fn field_header_id(engine: &TailEngine) -> egui::Id {
    egui::Id::unique("fields_header").with(&engine.path)
}

/// The cells of one row: each shown field clipped to its column, then the message.
/// A line without the parser's shape (or a continuation line) runs across the columns,
/// dimmed when it is not a continuation. `spans` gives a cell text its rule, label and
/// search spans.
fn draw_field_cells(
    ui: &mut Ui,
    layout: &ColumnLayout,
    fields: Option<&crate::fields::RowFields>,
    line: &str,
    style: &CellStyle,
    theme: &CyberTheme,
    spans: &dyn Fn(&str) -> Vec<HighlightSpan>,
) -> Vec<CellGalley> {
    let format = |color: Color32| egui::TextFormat {
        font_id: style.font_id.clone(),
        color,
        background: style.bg.unwrap_or(Color32::TRANSPARENT),
        ..Default::default()
    };
    // The message (or the whole line) on one line after the cells, as a label would be.
    let label = |ui: &mut Ui, text: &str, color: Color32| -> CellGalley {
        let job = span_layout_job(text, style.font_id, format(color), &spans(text), theme);
        let galley = ui.ctx().fonts_mut(|f| f.layout_job(job));
        let (rect, _) = ui.allocate_exact_size(
            egui::vec2(galley.size().x, style.row_height.max(galley.size().y)),
            egui::Sense::hover(),
        );
        let pos = egui::pos2(rect.left(), rect.center().y - galley.size().y / 2.0);
        ui.painter().galley(pos, galley.clone(), color);
        (galley, pos, rect.x_range())
    };
    let Some(fields) = fields.filter(|f| f.shaped) else {
        let color = if TailEngine::is_stacktrace_continuation(line) || style.bg.is_some() {
            style.text
        } else {
            style.text.gamma_multiply(0.6)
        };
        return vec![label(ui, line, color)];
    };
    // One allocation for all the cells, placed by `cell_rects` as the header places its
    // names: allocating each cell on its own added egui's item spacing after every one.
    let total: f32 = layout.widths.iter().sum();
    let (all, _) =
        ui.allocate_exact_size(egui::vec2(total, style.row_height), egui::Sense::hover());
    let painter = ui.painter().clone();
    let (pinned, pinned_w) = layout.pinned_width(ui.clip_rect().width());
    let mut cells = paint_field_cells(
        ui,
        &painter,
        all.left_top(),
        layout,
        pinned..layout.keys.len(),
        0.0,
        fields,
        style,
        theme,
        spans,
    );
    cells.push(label(ui, &fields.message(&layout.keys), style.text));
    if pinned > 0 {
        // Painted last, over the scrolled cells and the message.
        let shift = pin_shift(all.left(), ui.clip_rect().left());
        if shift > 0.0 {
            let area = egui::Rect::from_min_size(
                egui::pos2(all.left() + shift, all.top()),
                egui::vec2(pinned_w, style.row_height),
            );
            painter.rect_filled(area, 0.0, style.bg.unwrap_or(theme.bg_color().into()));
            painter.vline(
                area.right() - 0.5,
                area.y_range(),
                Stroke::new(1.0, theme.border_color().gamma_multiply(0.6)),
            );
        }
        let mut front = paint_field_cells(
            ui,
            &painter,
            all.left_top(),
            layout,
            0..pinned,
            shift,
            fields,
            style,
            theme,
            spans,
        );
        // The pinned cells first: a pointer over them picks them, not the cell under.
        front.append(&mut cells);
        cells = front;
    }
    cells
}

/// A cell's text as drawn: its galley, where, and the columns it may take (a character
/// selection stays inside them).
type CellGalley = (std::sync::Arc<egui::Galley>, egui::Pos2, egui::Rangef);

/// The cell a character selection of row `line` works on: the one under the press
/// (the drag stays in the cell it started in), else the one holding the selection.
fn cell_for_selection(
    ui: &Ui,
    cells: &[CellGalley],
    current: Option<&CharSelection>,
    line: usize,
) -> Option<(std::sync::Arc<egui::Galley>, egui::Pos2)> {
    let at = ui.input(|i| i.pointer.press_origin().or(i.pointer.interact_pos()));
    at.and_then(|p| cells.iter().find(|(_, _, x)| x.contains(p.x)))
        .or_else(|| {
            current
                .filter(|sel| sel.line == line)
                .and_then(|sel| cells.iter().find(|(g, _, _)| g.text() == sel.text))
        })
        .map(|(g, pos, _)| (g.clone(), *pos))
}

/// Paints the field cells `range` of a row from `origin`, each clipped to its column and
/// moved right by `shift` (pinned cells kept in view; the message is the caller's).
#[allow(clippy::too_many_arguments)]
fn paint_field_cells(
    ui: &Ui,
    painter: &egui::Painter,
    origin: egui::Pos2,
    layout: &ColumnLayout,
    range: std::ops::Range<usize>,
    shift: f32,
    fields: &crate::fields::RowFields,
    style: &CellStyle,
    theme: &CyberTheme,
    spans: &dyn Fn(&str) -> Vec<HighlightSpan>,
) -> Vec<CellGalley> {
    let format = |color: Color32| egui::TextFormat {
        font_id: style.font_id.clone(),
        color,
        background: style.bg.unwrap_or(Color32::TRANSPARENT),
        ..Default::default()
    };
    let mut out = Vec::new();
    let cells = cell_rects(origin, style.row_height, &layout.widths);
    for (key, rect) in layout
        .keys
        .iter()
        .zip(cells)
        .take(range.end)
        .skip(range.start)
    {
        let rect = rect.translate(egui::vec2(shift, 0.0));
        if let Some(bg) = style.bg {
            painter.rect_filled(rect, 0.0, bg);
        }
        let Some(value) = fields.get(key) else {
            continue;
        };
        let mut color = style.text;
        if style.level_colors && LEVEL_KEYS.contains(&key.as_str()) {
            let level = crate::log_level::LogLevel::parse(value);
            if level != crate::log_level::LogLevel::Unknown {
                color = theme.level_color(level).into();
            }
        }
        let clip = rect
            .with_max_x(rect.max.x - layout.char_w)
            .intersect(ui.clip_rect());
        let job = span_layout_job(value, style.font_id, format(color), &spans(value), theme);
        let galley = ui.ctx().fonts_mut(|f| f.layout_job(job));
        let pos = egui::pos2(rect.left(), rect.center().y - galley.size().y / 2.0);
        painter
            .with_clip_rect(clip)
            .galley(pos, galley.clone(), color);
        out.push((galley, pos, clip.x_range()));
    }
    out
}

/// What the column header asked for this frame.
enum HeaderAction {
    Columns(Vec<String>),
    Width(String, u16),
    Reset,
    /// Statistics of this field.
    Stats(String),
    /// Operations grouped by this field.
    Operations(String),
    /// Plot this field over the timeline.
    Plot(String),
    /// Pin (true) or unpin the column.
    Pin(String, bool),
}

/// Header row of the column view: the field names over their columns (following the
/// rows' horizontal scroll), drag a name to move its column, drag its right edge to
/// resize it, right-click for hide / move / the fields shown / reset.
fn render_field_header(
    ui: &mut Ui,
    engine: &mut TailEngine,
    theme: &CyberTheme,
    lang: Language,
    layout: &ColumnLayout,
    font_size: f32,
    row_height: f32,
) {
    let id = field_header_id(engine);
    let cells_x: f32 = ui.data(|d| d.get_temp(id.with("cells_x"))).unwrap_or(0.0);
    let (rect, _) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), row_height + 4.0),
        egui::Sense::hover(),
    );
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 0.0, theme.panel_bg());
    painter.hline(
        rect.x_range(),
        rect.bottom() - 0.5,
        Stroke::new(1.0, theme.border_color().gamma_multiply(0.6)),
    );
    let font_id = egui::FontId::monospace(font_size);
    let mut action: Option<HeaderAction> = None;
    let left = rect.left() + cells_x - engine.current_scroll_x;
    let mut cells = cell_rects(egui::pos2(left, rect.top()), rect.height(), &layout.widths);
    let x = cells.last().map_or(left, |c| c.right());
    // Pinned names follow their cells: kept at the left edge once scrolled past it.
    let (pinned, pinned_w) = layout.pinned_width(rect.width());
    let shift = pin_shift(left, rect.left());
    for c in cells.iter_mut().take(pinned) {
        *c = c.translate(egui::vec2(shift, 0.0));
    }
    let pointer = ui.input(|i| i.pointer.interact_pos());
    // The pinned names last, over the scrolled ones (and first for the pointer).
    let order: Vec<usize> = (pinned..layout.keys.len()).chain(0..pinned).collect();
    for i in order {
        let (key, cell) = (&layout.keys[i], &cells[i]);
        if i == 0 && pinned > 0 && shift > 0.0 {
            let area = egui::Rect::from_min_size(cell.min, egui::vec2(pinned_w, rect.height()));
            painter.rect_filled(area, 0.0, theme.panel_bg());
            painter.vline(
                area.right() - 0.5,
                rect.y_range(),
                Stroke::new(1.0, theme.border_color().gamma_multiply(0.6)),
            );
        }
        let visible = cell.intersect(rect);
        if visible.width() <= 0.0 {
            continue;
        }
        painter
            .with_clip_rect(visible.with_max_x(cell.max.x - layout.char_w))
            .text(
                egui::pos2(cell.left(), cell.center().y),
                egui::Align2::LEFT_CENTER,
                key,
                font_id.clone(),
                theme.accent_color().into(),
            );
        let resp = ui
            .interact(visible, id.with(("cell", i)), egui::Sense::click_and_drag())
            .on_hover_cursor(egui::CursorIcon::Grab);
        // Drop position while a name is dragged: before the first column whose middle
        // is right of the pointer.
        let target = |px: f32| {
            cells
                .iter()
                .enumerate()
                .filter(|(j, c)| *j != i && c.center().x < px)
                .count()
        };
        if resp.dragged() {
            if let Some(p) = pointer {
                let t = target(p.x);
                let others: Vec<&egui::Rect> = cells
                    .iter()
                    .enumerate()
                    .filter(|(j, _)| *j != i)
                    .map(|(_, c)| c)
                    .collect();
                let at = others.get(t).map(|c| c.left()).unwrap_or(x);
                painter.vline(at, rect.y_range(), Stroke::new(2.0, theme.accent_color()));
            }
        }
        if resp.drag_stopped() {
            if let Some(p) = pointer {
                let t = target(p.x);
                let mut keys = layout.keys.clone();
                let moved = keys.remove(i);
                keys.insert(t.min(keys.len()), moved);
                if keys != layout.keys {
                    action = Some(HeaderAction::Columns(keys));
                }
            }
        }
        resp.context_menu(|ui| {
            if let Some(a) = header_menu(ui, engine, lang, layout, Some(i)) {
                action = Some(a);
            }
        });
        // Width handle on the right edge.
        let edge = cell.right() - layout.char_w * 0.5;
        let handle =
            egui::Rect::from_x_y_ranges(edge - 3.0..=edge + 3.0, rect.y_range()).intersect(rect);
        if handle.width() > 0.0 {
            let drag = ui
                .interact(handle, id.with(("width", i)), egui::Sense::drag())
                .on_hover_cursor(egui::CursorIcon::ResizeHorizontal);
            let start_id = id.with(("width_start", i));
            if drag.drag_started() {
                ui.data_mut(|d| d.insert_temp(start_id, engine.field_width(key)));
            }
            if drag.dragged() {
                let start: u16 = ui
                    .data(|d| d.get_temp(start_id))
                    .unwrap_or_else(|| engine.field_width(key));
                let moved = drag.total_drag_delta().map(|d| d.x).unwrap_or(0.0);
                let cells = (f32::from(start) + moved / layout.char_w).round().max(0.0) as u16;
                action = Some(HeaderAction::Width(key.clone(), cells));
            }
        }
    }
    // The message column: its name, and the same menu without a column.
    let message = egui::Rect::from_min_max(egui::pos2(x, rect.top()), rect.max);
    if message.width() > 0.0 {
        painter.text(
            egui::pos2(x, rect.center().y),
            egui::Align2::LEFT_CENTER,
            t(lang, "fields_message"),
            font_id,
            theme.text_dim().into(),
        );
    }
    let rest = message.intersect(rect);
    if rest.width() > 0.0 {
        ui.interact(rest, id.with("message"), egui::Sense::click())
            .context_menu(|ui| {
                if let Some(a) = header_menu(ui, engine, lang, layout, None) {
                    action = Some(a);
                }
            });
    }
    match action {
        Some(HeaderAction::Columns(keys)) => engine.set_field_columns(keys),
        Some(HeaderAction::Width(key, cells)) => engine.set_field_width(&key, cells),
        Some(HeaderAction::Reset) => engine.reset_field_columns(),
        Some(HeaderAction::Pin(key, on)) => engine.pin_column(&key, on),
        Some(HeaderAction::Stats(key)) => engine.stats_request = Some(Some(key)),
        Some(HeaderAction::Operations(key)) => engine.ops_request = Some(Some(key)),
        Some(HeaderAction::Plot(key)) => {
            if engine.add_plot(&key) && !engine.timeline_open {
                // Plotted over the histogram: it opens with it.
                engine.timeline_open = true;
                engine.request_timeline();
            }
        }
        None => return,
    }
    ui.ctx().request_repaint();
}

/// Right-click menu of the column header; `column` is the column clicked, if any.
fn header_menu(
    ui: &mut Ui,
    engine: &TailEngine,
    lang: Language,
    layout: &ColumnLayout,
    column: Option<usize>,
) -> Option<HeaderAction> {
    let mut action = None;
    let keys = &layout.keys;
    if let Some(i) = column {
        let pinned = i < layout.pinned;
        let (label, tip) = if pinned {
            ("fields_unpin", "fields_unpin_tip")
        } else {
            ("fields_pin", "fields_pin_tip")
        };
        if ui
            .button(format!("📌 {}", t(lang, label)))
            .on_hover_text(t(lang, tip))
            .clicked()
        {
            action = Some(HeaderAction::Pin(keys[i].clone(), !pinned));
            ui.close();
        }
        // The last column stays: no columns at all would read as the defaults.
        if ui
            .add_enabled(keys.len() > 1, egui::Button::new(t(lang, "fields_hide")))
            .on_disabled_hover_text(t(lang, "fields_min_columns_tip"))
            .clicked()
        {
            let mut next = keys.clone();
            next.remove(i);
            action = Some(HeaderAction::Columns(next));
            ui.close();
        }
        if ui
            .add_enabled(i > 0, egui::Button::new(t(lang, "fields_move_left")))
            .on_disabled_hover_text(t(lang, "already_at_left"))
            .clicked()
        {
            let mut next = keys.clone();
            next.swap(i, i - 1);
            action = Some(HeaderAction::Columns(next));
            ui.close();
        }
        if ui
            .add_enabled(
                i + 1 < keys.len(),
                egui::Button::new(t(lang, "fields_move_right")),
            )
            .on_disabled_hover_text(t(lang, "already_at_right"))
            .clicked()
        {
            let mut next = keys.clone();
            next.swap(i, i + 1);
            action = Some(HeaderAction::Columns(next));
            ui.close();
        }
        if ui
            .button(format!(
                "📊 {}",
                t(lang, "stats_of_field").replace("{0}", &keys[i])
            ))
            .clicked()
        {
            action = Some(HeaderAction::Stats(keys[i].clone()));
            ui.close();
        }
        if ui
            .button(format!(
                "⏱ {}",
                t(lang, "ops_by_field").replace("{0}", &keys[i])
            ))
            .clicked()
        {
            action = Some(HeaderAction::Operations(keys[i].clone()));
            ui.close();
        }
        let plotted = engine.plots().iter().any(|p| p.key == keys[i]);
        let room = engine.plots().len() < crate::plot::MAX_PLOTS;
        if ui
            .add_enabled(
                !plotted && room,
                egui::Button::new(format!("📈 {}", t(lang, "plot_over_time"))),
            )
            .on_hover_text(t(lang, "plot_over_time_tip"))
            .on_disabled_hover_text(t(lang, "plot_full"))
            .clicked()
        {
            action = Some(HeaderAction::Plot(keys[i].clone()));
            ui.close();
        }
        ui.separator();
    }
    ui.label(RichText::new(t(lang, "fields_shown")).strong());
    ScrollArea::vertical().max_height(300.0).show(ui, |ui| {
        for key in engine.field_catalogue().keys() {
            let mut shown = keys.contains(key);
            let can_change = !shown || keys.len() > 1;
            if ui
                .add_enabled(
                    can_change,
                    egui::Checkbox::new(&mut shown, RichText::new(key).monospace()),
                )
                .on_disabled_hover_text(t(lang, "fields_min_columns_tip"))
                .changed()
            {
                let mut next = keys.clone();
                if shown {
                    next.push(key.clone());
                } else {
                    next.retain(|k| k != key);
                }
                action = Some(HeaderAction::Columns(next));
            }
        }
    });
    if engine.field_catalogue().more {
        ui.label(RichText::new(t(lang, "fields_more")).small().weak());
    }
    ui.separator();
    if ui.button(t(lang, "fields_reset")).clicked() {
        action = Some(HeaderAction::Reset);
        ui.close();
    }
    action
}

/// What the user did on the rows this frame: a row click with its modifiers, a JSON
/// expander toggle `(line, was_expanded)`, and an external tool picked from the row
/// context menu `(tool index, line)`.
type RowInteractions = (
    Option<(usize, egui::Modifiers)>,
    Option<(usize, bool)>,
    Option<(usize, usize)>,
);

/// The `🙈 N hidden` button of the filter row: a menu listing each hidden range with the
/// text of its first line and Show, then Show all.
fn render_hidden_menu(ui: &mut Ui, engine: &mut TailEngine, theme: &CyberTheme, lang: Language) {
    let count = engine.hidden_count();
    let label = RichText::new(format!(
        "🙈 {}",
        t(lang, "hidden_count").replace("{count}", &count.to_string())
    ))
    .monospace()
    .size(11.0)
    .color(theme.warn_color());
    let mut show: Option<usize> = None;
    let mut show_all = false;
    let ranges: Vec<(usize, usize)> = engine.hidden_ranges().to_vec();
    ui.menu_button(label, |ui| {
        egui::ScrollArea::vertical()
            .max_height(320.0)
            .show(ui, |ui| {
                for (i, &(a, b)) in ranges.iter().enumerate() {
                    let lines = if a == b {
                        format!("{}", a + 1)
                    } else {
                        format!("{}-{}", a + 1, b + 1)
                    };
                    let first = engine.get_line(a).unwrap_or_default();
                    let first: String = first.chars().take(60).collect();
                    ui.horizontal(|ui| {
                        if ui.small_button(t(lang, "hidden_show")).clicked() {
                            show = Some(i);
                        }
                        ui.label(RichText::new(lines).monospace().strong());
                        ui.label(RichText::new(first).monospace().color(theme.text_dim()));
                    });
                }
            });
        ui.separator();
        if ui.button(t(lang, "hidden_show_all")).clicked() {
            show_all = true;
            ui.close();
        }
    })
    .response
    .on_hover_text(t(lang, "hidden_tip"));
    if show_all {
        engine.show_all_hidden();
    } else if let Some(i) = show {
        engine.show_hidden_range(i);
    }
}

/// Lines picked in a row context menu this frame, applied once the rows are drawn.
#[derive(Debug, Default)]
struct RowMenuPicks {
    /// Time anchor to toggle.
    anchor: Option<usize>,
    /// Line to show in context.
    context: Option<usize>,
    /// Line whose bookmark note to edit, and line whose bookmark to remove.
    note: Option<usize>,
    remove_bookmark: Option<usize>,
    /// Line whose row asked for a copy, and whether as shown.
    copy: Option<(usize, bool)>,
    /// Line whose row asked for Copy as excerpt.
    excerpt: Option<usize>,
    /// Line whose logging statement to look up.
    log_statement: Option<usize>,
    /// Token to outline (or to clear when it is the outlined one).
    token: Option<String>,
    /// Rule picked in "Next line of rule" and the row it was picked on.
    rule: Option<(usize, usize)>,
    /// Search scope picked: in the selection, from here, up to here.
    scope: Option<SearchScope>,
    /// The characters selected inside a row, to put on the clipboard.
    copy_chars: Option<String>,
    /// Row whose selection goes to the scratchpad, and whether with a reference line.
    scratch: Option<(usize, bool)>,
    /// "Open filter as new tab" was picked.
    filter_tab: bool,
    /// "Hide lines" was picked on this row: the selection when the row is in it.
    hide: Option<usize>,
    /// "Create format from these lines" was picked on this row.
    format: Option<usize>,
    /// Row a compare was asked on, and what it is.
    compare: Option<(usize, crate::compare::CompareRequest)>,
    /// A source location to open, and where.
    source: Option<(crate::source_links::Location, crate::source_links::Target)>,
}

impl RowMenuPicks {
    fn apply(self, ui: &Ui, engine: &mut TailEngine) {
        if let Some(request) = self.source {
            engine.source_request = Some(request);
        }
        if let Some(line) = self.anchor {
            engine.toggle_time_anchor(line);
        }
        if let Some(line) = self.hide {
            engine.hide_selection_or_row(Some(line));
        }
        if let Some(line) = self.context {
            // A derived stream shows the line in its source.
            match engine.derived.as_ref().and_then(|d| d.source_line(line)) {
                Some(source_line) => engine.source_context_request = Some(source_line),
                None => {
                    engine.enter_context(line);
                }
            }
        }
        if self.filter_tab {
            engine.filter_tab_request = true;
        }
        if let Some(line) = self.format {
            engine.format_request = Some(line);
        }
        if let Some((line, request)) = self.compare {
            // A menu opened outside the selection selects that row, as the other row
            // actions do; inside it the selection stays (a pair always keeps both).
            if request != crate::compare::CompareRequest::SelectedPair && !engine.is_selected(line)
            {
                engine.select_row(line);
            }
            engine.compare_request = Some(request);
        }
        if let Some(line) = self.note {
            engine.open_note_editor(line);
        }
        if let Some(line) = self.remove_bookmark {
            engine.remove_bookmark(line);
        }
        if let Some(token) = self.token {
            engine.toggle_selection_token(Some(&token));
        }
        if let Some((rule, line)) = self.rule {
            // The walk starts at once and runs at the top of the next frame.
            let _ = engine.start_rule_seek(Some(rule), true, line);
            ui.ctx().request_repaint();
        }
        if let Some(scope) = self.scope {
            engine.set_search_scope(scope);
            if let Some(target) = engine.current_search_line() {
                engine.pending_jump = Some(target);
            }
            ui.ctx().request_repaint();
        }
        if let Some(text) = self.copy_chars {
            ui.ctx().copy_text(text);
        }
        if let Some((line, with_reference)) = self.scratch {
            if !engine.is_selected(line) {
                engine.select_row(line);
            }
            engine.scratch_request = Some(with_reference);
        }
        apply_copy_pick(ui, engine, self.copy);
        apply_excerpt_pick(ui, engine, self.excerpt);
        if let Some(line) = self.log_statement {
            engine.log_statement_request = Some(line);
        }
    }
}

/// The `×N` badge of a group's first row: accented while collapsed, dimmed once expanded.
fn collapse_badge_text(c: CollapsedRow, theme: &CyberTheme, font_size: f32) -> RichText {
    let color = if c.open {
        theme.text_dim()
    } else {
        theme.warn_color()
    };
    RichText::new(format!("{} ", crate::collapse::badge_text(c.count)))
        .monospace()
        .strong()
        .size(font_size)
        .color(color)
}

/// Tooltip of a group's badge: the repetitions, the lines they span, their first and
/// last timestamp once the stream is timed, and what a click does.
fn collapse_badge_tip(engine: &TailEngine, c: CollapsedRow, lang: Language) -> String {
    let mut tip = t(lang, "collapse_badge_tip")
        .replace("{n}", &group_thousands(c.count as usize))
        .replace("{first}", &group_thousands(c.first_line + 1))
        .replace("{last}", &group_thousands(c.last_line + 1));
    if let (Some(from), Some(to)) = (
        engine.line_timestamp(c.first_line),
        engine.line_timestamp(c.last_line),
    ) {
        tip.push_str(&format!(
            "\n🕘 {} → {}",
            crate::timestamp::format_millis(engine.to_display_clock(from)),
            crate::timestamp::format_millis(engine.to_display_clock(to))
        ));
    }
    tip.push('\n');
    tip.push_str(t(
        lang,
        if c.open {
            "collapse_badge_fold"
        } else {
            "collapse_badge_expand"
        },
    ));
    tip
}

/// The row context menu, presets menu and filter row entries run from the command
/// palette: the row ones apply to `TailEngine::current_row`, the row an external tool
/// or a stream-menu action applies to. Other actions are ignored here.
fn apply_row_action(
    ui: &Ui,
    engine: &mut TailEngine,
    action: ActionId,
    presets: &[FilterPreset],
    events: &mut PresetEvents,
) {
    let row = engine.current_row();
    match action {
        ActionId::CopyAsShown => apply_copy_pick(ui, engine, row.map(|r| (r, true))),
        ActionId::CopyExcerpt => apply_excerpt_pick(ui, engine, row),
        ActionId::BookmarkNote => {
            if let Some(row) = row {
                engine.open_note_editor(row);
            }
        }
        ActionId::BookmarkRemove => {
            if let Some(row) = row {
                engine.remove_bookmark(row);
            }
        }
        ActionId::BookmarkClear => engine.clear_bookmarks(),
        ActionId::TimeAnchorSet => {
            if let Some(row) = row.filter(|r| engine.time_anchor() != Some(*r)) {
                engine.toggle_time_anchor(row);
            }
        }
        ActionId::TimeAnchorClear => {
            // Toggling the anchor line clears it.
            if let Some(current) = engine.time_anchor() {
                engine.toggle_time_anchor(current);
            }
        }
        ActionId::Timeline => {
            engine.timeline_open = !engine.timeline_open;
            engine.timeline_dirty = true;
        }
        // The column view, on a stream with a field parser.
        ActionId::ColumnView if engine.field_parser().is_some() => {
            engine.set_fields_view(!engine.fields_view());
        }
        ActionId::PresetSave => {
            let name = match crate::filter_preset::preset_label(presets, engine) {
                PresetLabel::Matches(name) | PresetLabel::Modified(name) => name.to_string(),
                PresetLabel::None => String::new(),
            };
            let draft = PresetSaveDraft {
                name,
                with_time: engine.is_time_filtered(),
            };
            ui.ctx()
                .data_mut(|d| d.insert_temp(preset_save_id(engine), draft));
        }
        ActionId::PresetManage => events.open_filters = Some(engine.path.clone()),
        _ => return,
    }
    ui.ctx().request_repaint();
}

/// Copies what the row context menu asked for, `(line, as shown)`: the selection when
/// the clicked row is part of it, else the clicked row alone.
fn apply_copy_pick(ui: &Ui, engine: &mut TailEngine, pick: Option<(usize, bool)>) {
    let Some((line, as_shown)) = pick else {
        return;
    };
    if !engine.is_selected(line) {
        engine.select_row(line);
    }
    let text = if as_shown {
        engine.copy_selection_as_shown()
    } else {
        engine.copy_selection_text()
    };
    if let Some(text) = text {
        ui.ctx().copy_text(text);
    }
}

/// Copy as excerpt from the row menu or the palette: the selection when the row is part of
/// it, else the row alone, in the settings' flavour.
fn apply_excerpt_pick(ui: &Ui, engine: &mut TailEngine, line: Option<usize>) {
    let Some(line) = line else {
        return;
    };
    if !engine.is_selected(line) {
        engine.select_row(line);
    }
    let lines = engine.selected_lines();
    if let Some(text) = crate::export::excerpt(engine, &lines, engine.excerpt_flavour) {
        ui.ctx().copy_text(text);
    }
}

/// A row's text and spans after the time display, and the replaced timestamp range
/// with its text as written.
type TimedRow<'a> = (
    std::borrow::Cow<'a, str>,
    Option<crate::tail_engine::SpanHighlight>,
    Option<(usize, usize, String)>,
);

/// A drawn row's text with its leading timestamp in the stream's time display, the
/// spans moved to match, and the replaced range with the text as written (for its
/// tooltip). Unchanged "as written" or without a timestamp.
fn display_row_time<'a>(
    engine: &TailEngine,
    shown: std::borrow::Cow<'a, str>,
    spans: Option<crate::tail_engine::SpanHighlight>,
) -> TimedRow<'a> {
    match engine.display_time(&shown) {
        None => (shown, spans, None),
        Some((start, end, with)) => {
            let original = shown[start..end].to_string();
            let (text, spans) =
                crate::tail_engine::replace_with_spans(&shown, spans, start, end, &with);
            (
                std::borrow::Cow::Owned(text),
                spans,
                Some((start, start + with.len(), original)),
            )
        }
    }
}

/// Screen rectangle of the bytes `start..end` of a galley drawn at `pos` (on its first
/// row).
fn text_range_rect(galley: &egui::Galley, pos: egui::Pos2, start: usize, end: usize) -> egui::Rect {
    use egui::text::CCursor;
    let text = galley.text();
    let (start, end) = (start.min(text.len()), end.min(text.len()));
    if !text.is_char_boundary(start) || !text.is_char_boundary(end) {
        return egui::Rect::NOTHING;
    }
    let first = text[..start].chars().count();
    let last = first + text[start..end].chars().count();
    let a = galley.pos_from_cursor(CCursor::new(first));
    let b = galley.pos_from_cursor(CCursor::new(last));
    let right = if (a.min.y - b.min.y).abs() < 0.5 {
        b.min.x
    } else {
        galley.size().x
    };
    egui::Rect::from_min_max(a.min, egui::pos2(right, a.max.y)).translate(pos.to_vec2())
}

/// Where the token under the pointer is kept while a row's context menu is open.
fn menu_token_id(engine: &TailEngine) -> egui::Id {
    egui::Id::unique("row_menu_token").with(&engine.path)
}

/// Byte offset of character `idx` of `text` (its length past the end).
fn char_to_byte(text: &str, idx: usize) -> usize {
    text.char_indices().nth(idx).map_or(text.len(), |(i, _)| i)
}

/// What a press, a drag or a click on a row's text does to the character selection.
enum CharPick {
    Set(CharSelection),
    Clear,
}

/// Byte offset of the character boundary nearest to `pointer` in a galley drawn at
/// `pos`; the pointer is clamped into the galley, so a drag that leaves the row stays in
/// it (at its start or end).
fn byte_at(galley: &egui::Galley, pos: egui::Pos2, pointer: egui::Pos2) -> usize {
    let size = galley.size();
    let local = egui::vec2(
        (pointer.x - pos.x).clamp(0.0, size.x),
        (pointer.y - pos.y).clamp(0.0, (size.y - 1.0).max(0.0)),
    );
    let cursor = galley.cursor_from_pos(local);
    char_to_byte(galley.text(), cursor.index.0)
}

/// Whether `pointer` is over the text of a galley drawn at `pos`.
fn over_text(galley: &egui::Galley, pos: egui::Pos2, pointer: egui::Pos2) -> bool {
    egui::Rect::from_min_size(pos, galley.size()).contains(pointer)
}

/// The character selection on a row: a press on the text starts it (a caret), a drag
/// extends it inside the row, a click places the caret (or clears the selection off the
/// text), a double-click selects the token under the pointer and a triple-click the
/// whole text. `SHIFT` / `CTRL` clicks keep their row meaning. `galley` is laid out on
/// demand.
fn row_char_selection(
    ui: &Ui,
    current: Option<&CharSelection>,
    click: &egui::Response,
    line: usize,
    galley: impl FnOnce() -> Option<(std::sync::Arc<egui::Galley>, egui::Pos2)>,
) -> Option<CharPick> {
    let primary = egui::PointerButton::Primary;
    let started = click.drag_started_by(primary);
    let dragging = click.dragged_by(primary) && current.is_some_and(|sel| sel.line == line);
    let (triple, double, clicked) = (
        click.triple_clicked(),
        click.double_clicked(),
        click.clicked(),
    );
    if !(started || dragging || triple || double || clicked) {
        return None;
    }
    let modifiers = ui.input(|i| i.modifiers);
    if (started || (clicked && !double && !triple)) && (modifiers.shift || modifiers.command) {
        return None;
    }
    let now_at = click.interact_pointer_pos()?;
    // A drag is reported once the pointer has moved a few pixels: it starts where the
    // button went down, and its head is where the pointer is now.
    let pointer = if started {
        ui.input(|i| i.pointer.press_origin()).unwrap_or(now_at)
    } else {
        now_at
    };
    let Some((galley, pos)) = galley() else {
        return clicked.then_some(CharPick::Clear);
    };
    let on_text = over_text(&galley, pos, pointer);
    let text = galley.text();
    if started {
        return on_text.then(|| {
            CharPick::Set(CharSelection::new(
                line,
                text.to_string(),
                byte_at(&galley, pos, pointer),
                byte_at(&galley, pos, now_at),
            ))
        });
    }
    if dragging && !started {
        let sel = current?;
        return Some(CharPick::Set(CharSelection::new(
            line,
            sel.text.clone(),
            sel.anchor,
            byte_at(&galley, pos, pointer),
        )));
    }
    if !on_text {
        return (clicked || double).then_some(CharPick::Clear);
    }
    let at = byte_at(&galley, pos, pointer);
    if triple {
        return Some(CharPick::Set(CharSelection::new(
            line,
            text.to_string(),
            0,
            text.len(),
        )));
    }
    if double {
        // The token under the pointer: the character the pointer is on, not the
        // boundary after it.
        let local_x = pointer.x - pos.x;
        let mut idx = galley.cursor_from_pos(pointer - pos).index.0;
        if idx > 0 && local_x < galley.pos_from_cursor(egui::text::CCursor::new(idx)).min.x {
            idx -= 1;
        }
        return Some(
            match crate::tail_engine::token_at(text, char_to_byte(text, idx)) {
                Some((start, end)) => {
                    CharPick::Set(CharSelection::new(line, text.to_string(), start, end))
                }
                None => CharPick::Set(CharSelection::new(line, text.to_string(), at, at)),
            },
        );
    }
    // A press starts a selection; a click without a drag leaves a caret.
    Some(CharPick::Set(CharSelection::new(
        line,
        text.to_string(),
        at,
        at,
    )))
}

/// Paints a character selection (or its caret) over a row's galley drawn at `pos`.
fn paint_char_selection(
    painter: &egui::Painter,
    galley: &egui::Galley,
    pos: egui::Pos2,
    sel: &CharSelection,
    fill: Color32,
    caret: Color32,
) {
    use egui::text::CCursor;
    let text = galley.text();
    let clamp = |at: usize| {
        let mut at = at.min(text.len());
        while !text.is_char_boundary(at) {
            at -= 1;
        }
        text[..at].chars().count()
    };
    let range = sel.range();
    let (first, last) = (clamp(range.start), clamp(range.end));
    let a = galley.pos_from_cursor(CCursor::new(first));
    if first == last {
        let x = pos.x + a.min.x;
        painter.line_segment(
            [
                egui::pos2(x, pos.y + a.min.y),
                egui::pos2(x, pos.y + a.max.y),
            ],
            Stroke::new(1.0, caret),
        );
        return;
    }
    let b = galley.pos_from_cursor(CCursor::new(last));
    let width = galley.size().x;
    let mut rects = Vec::new();
    if (a.min.y - b.min.y).abs() < 0.5 {
        rects.push(egui::Rect::from_min_max(
            a.min,
            egui::pos2(b.min.x, a.max.y),
        ));
    } else {
        rects.push(egui::Rect::from_min_max(a.min, egui::pos2(width, a.max.y)));
        if b.min.y > a.max.y + 0.5 {
            rects.push(egui::Rect::from_min_max(
                egui::pos2(0.0, a.max.y),
                egui::pos2(width, b.min.y),
            ));
        }
        rects.push(egui::Rect::from_min_max(
            egui::pos2(0.0, b.min.y),
            egui::pos2(b.min.x, b.max.y),
        ));
    }
    for rect in rects {
        painter.rect_filled(rect.translate(pos.to_vec2()), 0.0, fill);
    }
}

/// The selection highlight token under `pointer` in a row's galley drawn at `pos` (see
/// `tail_engine::token_at`), `None` over empty space or a character no token has.
fn token_under(galley: &egui::Galley, pos: egui::Pos2, pointer: egui::Pos2) -> Option<String> {
    let local = pointer - pos;
    let size = galley.size();
    if local.x < 0.0 || local.y < 0.0 || local.x > size.x || local.y > size.y {
        return None;
    }
    let text = galley.text();
    let cursor = galley.cursor_from_pos(local);
    // The cursor is the nearest character boundary: past the middle of a character it
    // is the boundary after it.
    let mut idx = cursor.index.0;
    if idx > 0 && local.x < galley.pos_from_cursor(cursor).min.x {
        idx -= 1;
    }
    let (start, end) = crate::tail_engine::token_at(text, char_to_byte(text, idx))?;
    Some(text[start..end].to_string())
}

/// With Ctrl held over a row's text: the source location under the pointer is
/// underlined and the pointer becomes a hand; a click on it returns it. `galley` is laid
/// out on demand (only while Ctrl is held over the row).
fn source_link_pick(
    ui: &Ui,
    click: &egui::Response,
    galley: impl FnOnce() -> Option<(std::sync::Arc<egui::Galley>, egui::Pos2)>,
) -> Option<crate::source_links::Location> {
    if !click.hovered() || !ui.input(|i| i.modifiers.command) {
        return None;
    }
    let pointer = ui.input(|i| i.pointer.hover_pos())?;
    let (galley, pos) = galley()?;
    if !over_text(&galley, pos, pointer) {
        return None;
    }
    let text = galley.text();
    let local = pointer - pos;
    let cursor = galley.cursor_from_pos(local);
    let mut idx = cursor.index.0;
    if idx > 0 && local.x < galley.pos_from_cursor(cursor).min.x {
        idx -= 1;
    }
    let loc = crate::source_links::at(text, char_to_byte(text, idx))?;
    let rect = text_range_rect(&galley, pos, loc.start, loc.end);
    ui.painter().line_segment(
        [rect.left_bottom(), rect.right_bottom()],
        Stroke::new(1.0, ui.visuals().hyperlink_color),
    );
    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    click.clicked().then_some(loc)
}

/// Row menu entries of the source locations of line `line`: open in the editor, open in
/// FastTail (a submenu each when the line has several).
fn source_link_menu(
    ui: &mut Ui,
    engine: &TailEngine,
    line: usize,
    lang: Language,
    picks: &mut RowMenuPicks,
) {
    use crate::source_links::Target;
    let Some(text) = engine.get_line(line) else {
        return;
    };
    let mut locations = crate::source_links::find(&text);
    locations.truncate(8);
    let label = |l: &crate::source_links::Location| format!("{}:{}", l.path, l.line);
    match locations.as_slice() {
        [] => {}
        [loc] => {
            let open = format!("↗ {} ({})", t(lang, "src_open"), label(loc));
            if ui.button(RichText::new(open).monospace()).clicked() {
                picks.source = Some((loc.clone(), Target::Editor));
                ui.close();
            }
            if ui
                .button(RichText::new(format!("⧉ {}", t(lang, "src_open_here"))).monospace())
                .clicked()
            {
                picks.source = Some((loc.clone(), Target::Stream));
                ui.close();
            }
        }
        several => {
            for (key, icon, target) in [
                ("src_open", "↗", Target::Editor),
                ("src_open_here", "⧉", Target::Stream),
            ] {
                ui.menu_button(
                    RichText::new(format!("{icon} {}", t(lang, key))).monospace(),
                    |ui| {
                        for loc in several {
                            if ui.button(RichText::new(label(loc)).monospace()).clicked() {
                                picks.source = Some((loc.clone(), target));
                                ui.close();
                            }
                        }
                    },
                );
            }
        }
    }
}

/// A double-click or a right click on a row's text: the double-click toggles the
/// outlined token (empty space clears it), the right click keeps the token under the
/// pointer for the row menu. `galley` is laid out on demand (only on such a click).
fn row_token_clicks(
    ui: &Ui,
    engine: &TailEngine,
    click: &egui::Response,
    galley: impl FnOnce() -> Option<(std::sync::Arc<egui::Galley>, egui::Pos2)>,
    token_pick: &mut Option<Option<String>>,
) {
    let double = click.double_clicked();
    let secondary = click.secondary_clicked();
    if !double && !secondary {
        return;
    }
    let token = click.interact_pointer_pos().and_then(|pointer| {
        let (galley, pos) = galley()?;
        token_under(&galley, pos, pointer)
    });
    if double {
        *token_pick = Some(token);
    } else {
        let id = menu_token_id(engine);
        ui.ctx().data_mut(|d| {
            d.remove::<String>(id);
            if let Some(token) = token {
                d.insert_temp(id, token);
            }
        });
    }
}

/// Outlines every occurrence of `token` in a row's galley drawn at `pos`: a 1 px box
/// drawn over the text, which leaves the row's colours and spans alone.
fn outline_token(
    painter: &egui::Painter,
    galley: &egui::Galley,
    pos: egui::Pos2,
    token: &str,
    color: Color32,
) {
    use egui::text::CCursor;
    let text = galley.text();
    let stroke = Stroke::new(1.0, color);
    let draw = |rect: egui::Rect| {
        painter.rect_stroke(
            rect.translate(pos.to_vec2()).expand2(egui::vec2(1.0, 0.0)),
            2.0,
            stroke,
            egui::StrokeKind::Inside,
        );
    };
    for (start, end) in crate::tail_engine::token_occurrences(text, token) {
        let first = text[..start].chars().count();
        let last = first + text[start..end].chars().count();
        let a = galley.pos_from_cursor(CCursor::new(first));
        let b = galley.pos_from_cursor(CCursor::new(last));
        if (a.min.y - b.min.y).abs() < 0.5 {
            draw(egui::Rect::from_min_max(
                a.min,
                egui::pos2(b.min.x, a.max.y),
            ));
            continue;
        }
        // Wrapped over two rows or more: the part on each row.
        for row in &galley.rows {
            let r = row.rect();
            if r.max.y <= a.min.y + 0.5 || r.min.y >= b.max.y - 0.5 {
                continue;
            }
            let left = if (r.min.y - a.min.y).abs() < 0.5 {
                a.min.x
            } else {
                r.min.x
            };
            let right = if (r.min.y - b.min.y).abs() < 0.5 {
                b.min.x
            } else {
                r.max.x
            };
            if right > left {
                draw(egui::Rect::from_min_max(
                    egui::pos2(left, r.min.y),
                    egui::pos2(right, r.max.y),
                ));
            }
        }
    }
}

/// What the search scope editor holds while it is open: the typed line range and time
/// sides, and which of them was refused.
#[derive(Clone, Default)]
struct ScopeEdit {
    lines: String,
    from: String,
    to: String,
    lines_bad: bool,
    time_bad: (bool, bool),
}

/// The chip text of a scope: `⌖` for the whole view, `⌖ 1,200–5,000`, `⌖ 1,200–end`,
/// `⌖ 14:00–14:10`.
pub fn scope_chip_text(scope: &SearchScope, lang: Language) -> String {
    let side = |text: &str| {
        if text.trim().is_empty() {
            "…".to_string()
        } else {
            text.trim().to_string()
        }
    };
    match scope {
        SearchScope::All => "⌖".to_string(),
        SearchScope::Lines { first, last } => format!(
            "⌖ {}–{}",
            group_thousands(first + 1),
            last.map_or_else(
                || t(lang, "scope_end").to_string(),
                |l| group_thousands(l + 1)
            )
        ),
        SearchScope::Time { from, to } => format!("⌖ {}–{}", side(from), side(to)),
    }
}

/// The search scope chip beside the search box: a menu to pick the part of the view the
/// search covers (whole view, selection, lines, time), `✖` to go back to the whole view,
/// and a note when a truncation or reload reset it.
fn render_scope_chip(ui: &mut Ui, engine: &mut TailEngine, theme: &CyberTheme, lang: Language) {
    let all = engine.search_scope().is_all();
    let color = if all {
        theme.text_dim()
    } else {
        theme.accent_color()
    };
    let edit_id = egui::Id::unique("search_scope_edit").with(&engine.path);
    let mut edit: ScopeEdit = ui.ctx().data(|d| d.get_temp(edit_id)).unwrap_or_default();
    let mut picked: Option<SearchScope> = None;
    let chip = RichText::new(scope_chip_text(engine.search_scope(), lang))
        .monospace()
        .color(color);
    let menu = ui.menu_button(chip, |ui| {
        ui.set_min_width(260.0);
        if ui
            .button(RichText::new(t(lang, "scope_whole_view")).monospace())
            .clicked()
        {
            picked = Some(SearchScope::All);
            ui.close();
        }
        let selection = engine.selection_bounds();
        if ui
            .add_enabled(
                selection.is_some(),
                egui::Button::new(RichText::new(t(lang, "scope_in_selection")).monospace()),
            )
            .on_disabled_hover_text(t(lang, "palette_no_selection"))
            .clicked()
        {
            if let Some((first, last)) = selection {
                picked = Some(SearchScope::Lines {
                    first,
                    last: Some(last),
                });
                ui.close();
            }
        }
        ui.separator();
        ui.label(RichText::new(t(lang, "scope_lines")).monospace().size(11.0));
        ui.horizontal(|ui| {
            let mut field = egui::TextEdit::singleline(&mut edit.lines)
                .hint_text("1200-5000")
                .desired_width(150.0);
            if edit.lines_bad {
                field = field.text_color(theme.warn_color().into());
            }
            let resp = ui.add(field).on_hover_text(t(lang, "tip_scope_lines"));
            let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if ui.button("OK").clicked() || enter {
                match SearchScope::parse_lines(&edit.lines) {
                    Some(scope) => {
                        edit.lines_bad = false;
                        picked = Some(scope);
                        ui.close();
                    }
                    None => edit.lines_bad = true,
                }
            }
        });
        if edit.lines_bad {
            ui.label(
                RichText::new(t(lang, "goto_invalid"))
                    .monospace()
                    .size(11.0)
                    .color(theme.warn_color()),
            );
        }
        ui.separator();
        ui.label(
            RichText::new(t(lang, "search_scope_time"))
                .monospace()
                .size(11.0),
        );
        let untimed = engine.timestamps_complete() && !engine.timestamps_usable();
        ui.add_enabled_ui(!untimed, |ui| {
            ui.horizontal(|ui| {
                let mut enter = false;
                for (text, bad, hint) in [
                    (&mut edit.from, edit.time_bad.0, "time_from_hint"),
                    (&mut edit.to, edit.time_bad.1, "time_to_hint"),
                ] {
                    let mut field = egui::TextEdit::singleline(text)
                        .hint_text(t(lang, hint))
                        .desired_width(110.0);
                    if bad {
                        field = field.text_color(theme.warn_color().into());
                    }
                    let resp = ui.add(field);
                    enter |= resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                }
                if ui.button("OK").clicked() || enter {
                    let scope = SearchScope::Time {
                        from: edit.from.clone(),
                        to: edit.to.clone(),
                    };
                    let (from_ok, to_ok) = engine.set_search_scope(scope);
                    edit.time_bad = (!from_ok, !to_ok);
                    if from_ok && to_ok {
                        // Shown like the other picks (the hits may still wait for timing).
                        if let Some(target) = engine.current_search_line() {
                            engine.pending_jump = Some(target);
                        }
                        ui.close();
                    }
                }
            });
        });
        if untimed {
            ui.label(
                RichText::new(t(lang, "time_range_unavailable"))
                    .monospace()
                    .size(11.0)
                    .color(theme.text_dim()),
            );
        } else if edit.time_bad.0 || edit.time_bad.1 {
            ui.label(
                RichText::new(t(lang, "time_range_invalid"))
                    .monospace()
                    .size(11.0)
                    .color(theme.warn_color()),
            );
        }
    });
    menu.response.on_hover_text(t(lang, "tip_search_scope"));
    ui.ctx().data_mut(|d| d.insert_temp(edit_id, edit));
    if !all
        && ui
            .small_button("✖")
            .on_hover_text(t(lang, "scope_clear"))
            .clicked()
    {
        picked = Some(SearchScope::All);
    }
    if let Some(scope) = picked {
        engine.set_search_scope(scope);
        if let Some(target) = engine.current_search_line() {
            engine.pending_jump = Some(target);
        }
        ui.ctx().request_repaint();
    }
    if engine.search_scope_reset {
        ui.label(
            RichText::new(t(lang, "scope_reset"))
                .monospace()
                .size(11.0)
                .color(theme.warn_color()),
        );
    }
    if matches!(engine.search_scope(), SearchScope::Time { .. }) {
        if !engine.timestamps_complete() {
            ui.label(RichText::new("⏳").monospace().color(theme.warn_color()));
        } else if !engine.timestamps_usable() {
            // Timed at last, without usable timestamps: say why nothing matches.
            ui.label(
                RichText::new(t(lang, "time_range_unavailable"))
                    .monospace()
                    .size(11.0)
                    .color(theme.warn_color()),
            )
            .on_hover_text(t(lang, "time_range_unavailable_tip"));
        }
    }
}

/// Row context menu: the two copies (every underlying line, or as shown), the bookmark
/// note and removal, the line in context on a filtered stream, the time anchor entries
/// while the time delta column is shown (`anchor` is `Some(current anchor)` then), all
/// recorded in `picks`, and the external tools, recorded in `tool_run`.
#[allow(clippy::too_many_arguments)]
fn row_context_menu(
    click: &egui::Response,
    engine: &TailEngine,
    line: usize,
    lang: Language,
    anchor: Option<Option<usize>>,
    tools: &[ExternalTool],
    tool_run: &mut Option<(usize, usize)>,
    filtered: bool,
    bookmarked: bool,
    picks: &mut RowMenuPicks,
) {
    click.context_menu(|ui| {
        ui.set_min_width(160.0);
        if ui
            .button(
                RichText::new(crate::ui::keys::with_key(
                    t(lang, "copy_rows"),
                    crate::actions::ActionId::Copy,
                ))
                .monospace(),
            )
            .clicked()
        {
            picks.copy = Some((line, false));
            ui.close();
        }
        if ui
            .button(RichText::new(t(lang, "copy_as_shown")).monospace())
            .clicked()
        {
            picks.copy = Some((line, true));
            ui.close();
        }
        if ui
            .button(RichText::new(t(lang, "copy_excerpt")).monospace())
            .on_hover_text(t(lang, "copy_excerpt_tip"))
            .clicked()
        {
            picks.excerpt = Some(line);
            ui.close();
        }
        source_link_menu(ui, engine, line, lang, picks);
        if ui
            .button(RichText::new(t(lang, "log2src_go")).monospace())
            .on_hover_text(t(lang, "log2src_tip"))
            .clicked()
        {
            picks.log_statement = Some(line);
            ui.close();
        }
        if let Some(text) = engine
            .char_selection
            .as_ref()
            .filter(|sel| !sel.is_empty())
            .map(|sel| sel.selected().to_string())
        {
            if ui
                .button(RichText::new(t(lang, "copy_selected_text")).monospace())
                .clicked()
            {
                picks.copy_chars = Some(text);
                ui.close();
            }
        }
        if ui
            .button(
                RichText::new(format!(
                    "🗒 {}",
                    crate::ui::keys::with_key(
                        t(lang, "scratch_send"),
                        crate::actions::ActionId::ScratchpadSend
                    )
                ))
                .monospace(),
            )
            .clicked()
        {
            picks.scratch = Some((line, true));
            ui.close();
        }
        // Compare: two selected rows, or the selection against a marked one.
        {
            use crate::compare::CompareRequest as C;
            let pair = !engine.selection_all && engine.selection.len() == 2;
            let marked: Option<String> = ui
                .ctx()
                .data(|d| d.get_temp(crate::ui::compare_tab::mark_id()));
            ui.menu_button(
                RichText::new(format!("⇄ {}", t(lang, "compare_menu"))).monospace(),
                |ui| {
                    if ui
                        .add_enabled(
                            pair,
                            egui::Button::new(
                                RichText::new(t(lang, "compare_selected")).monospace(),
                            ),
                        )
                        .on_disabled_hover_text(t(lang, "compare_selected_tip"))
                        .clicked()
                    {
                        picks.compare = Some((line, C::SelectedPair));
                        ui.close();
                    }
                    if ui
                        .button(RichText::new(t(lang, "compare_mark")).monospace())
                        .clicked()
                    {
                        picks.compare = Some((line, C::Mark));
                        ui.close();
                    }
                    if let Some(label) = marked {
                        let text = t(lang, "compare_with_mark").replace("{mark}", &label);
                        if ui.button(RichText::new(text).monospace()).clicked() {
                            picks.compare = Some((line, C::WithMark));
                            ui.close();
                        }
                    }
                },
            );
        }
        if ui
            .button(RichText::new(format!("🗒 {}", t(lang, "scratch_send_plain"))).monospace())
            .clicked()
        {
            picks.scratch = Some((line, false));
            ui.close();
        }
        // Search scope: the selection, from this line to the end, or up to it.
        ui.separator();
        if let Some((first, last)) = engine.selection_bounds() {
            if ui
                .button(RichText::new(format!("⌖ {}", t(lang, "scope_in_selection"))).monospace())
                .clicked()
            {
                picks.scope = Some(SearchScope::Lines {
                    first,
                    last: Some(last),
                });
                ui.close();
            }
        }
        if ui
            .button(RichText::new(format!("⌖ {}", t(lang, "scope_from_here"))).monospace())
            .clicked()
        {
            picks.scope = Some(SearchScope::Lines {
                first: line,
                last: None,
            });
            ui.close();
        }
        if ui
            .button(RichText::new(format!("⌖ {}", t(lang, "scope_up_to_here"))).monospace())
            .clicked()
        {
            picks.scope = Some(SearchScope::Lines {
                first: 0,
                last: Some(line),
            });
            ui.close();
        }
        // The token under the pointer (where the menu was opened) and the rules the row
        // matches: the same as a double-click and as F4.
        let token: Option<String> = ui.ctx().data(|d| d.get_temp(menu_token_id(engine)));
        let rules = engine
            .get_line(line)
            .map(|text| engine.rules_matching(&text))
            .unwrap_or_default();
        if token.is_some() || !rules.is_empty() {
            ui.separator();
        }
        if let Some(token) = token {
            let (key, icon) = if engine.selection_token() == Some(token.as_str()) {
                ("selection_hl_clear", "▢")
            } else {
                ("selection_hl_menu", "▣")
            };
            let label = format!("{icon} {}", t(lang, key).replace("{token}", &token));
            if ui.button(RichText::new(label).monospace()).clicked() {
                picks.token = Some(token);
                ui.close();
            }
        }
        if !rules.is_empty() {
            ui.menu_button(
                RichText::new(format!(
                    "⇣ {}",
                    crate::ui::keys::with_key(
                        t(lang, "rule_next_menu"),
                        crate::actions::ActionId::RuleNext
                    )
                ))
                .monospace(),
                |ui| {
                    for (index, pattern) in rules {
                        let current = engine.rule_cursor() == Some(index);
                        let mark = if current { "▶" } else { " " };
                        let text = format!("{mark} #{} {pattern}", index + 1);
                        if ui.button(RichText::new(text).monospace()).clicked() {
                            picks.rule = Some((index, line));
                            ui.close();
                        }
                    }
                },
            );
        }
        ui.separator();
        if ui
            .button(RichText::new(format!("✏ {}", t(lang, "bookmark_note_menu"))).monospace())
            .clicked()
        {
            picks.note = Some(line);
            ui.close();
        }
        if bookmarked
            && ui
                .button(
                    RichText::new(format!(
                        "☆ {}",
                        crate::ui::keys::with_key(
                            t(lang, "bookmark_remove"),
                            crate::actions::ActionId::BookmarkToggle
                        )
                    ))
                    .monospace(),
                )
                .clicked()
        {
            picks.remove_bookmark = Some(line);
            ui.close();
        }
        if filtered || anchor.is_some() || !tools.is_empty() {
            ui.separator();
        }
        // On a filtered stream: the same line in the full log (CTRL + K); on a derived
        // stream, in its source.
        let filtered = filtered || engine.derived.is_some();
        if engine.is_filter_active()
            && ui
                .button(RichText::new(format!("⧉ {}", t(lang, "filter_tab_open"))).monospace())
                .clicked()
        {
            picks.filter_tab = true;
            ui.close();
        }
        if engine.context_line().is_none()
            && ui
                .button(
                    RichText::new(format!(
                        "🙈 {}",
                        crate::ui::keys::with_key(
                            t(lang, "hide_lines"),
                            crate::actions::ActionId::HideLines
                        )
                    ))
                    .monospace(),
                )
                .on_hover_text(t(lang, "hide_lines_tip"))
                .clicked()
        {
            picks.hide = Some(line);
            ui.close();
        }
        if ui
            .button(RichText::new(format!("◇ {}", t(lang, "fmt_from_lines"))).monospace())
            .on_hover_text(t(lang, "fmt_from_lines_tip"))
            .clicked()
        {
            picks.format = Some(line);
            ui.close();
        }
        if filtered {
            if ui
                .button(
                    RichText::new(format!(
                        "◆ {}",
                        crate::ui::keys::with_key(
                            t(lang, "context_show"),
                            crate::actions::ActionId::ShowContext
                        )
                    ))
                    .monospace(),
                )
                .clicked()
            {
                picks.context = Some(line);
                ui.close();
            }
            if anchor.is_some() || !tools.is_empty() {
                ui.separator();
            }
        }
        if let Some(current) = anchor {
            if current != Some(line)
                && ui
                    .button(RichText::new(format!("⚓ {}", t(lang, "time_anchor_set"))).monospace())
                    .clicked()
            {
                picks.anchor = Some(line);
                ui.close();
            }
            if let Some(current) = current {
                if ui
                    .button(RichText::new(t(lang, "time_anchor_clear")).monospace())
                    .clicked()
                {
                    // Toggling the anchor line clears it.
                    picks.anchor = Some(current);
                    ui.close();
                }
            }
            if !tools.is_empty() {
                ui.separator();
            }
        }
        for (ti, tool) in tools.iter().enumerate() {
            if ui
                .button(RichText::new(format!("▶ {}", tool.name)).monospace())
                .clicked()
            {
                *tool_run = Some((ti, line));
                ui.close();
            }
        }
    });
}

/// Opacity of the rule, label, ANSI and level colours of a context row.
const CONTEXT_ROW_OPACITY: f32 = 0.55;

/// A row style drawn on a context row: its colours at reduced opacity.
fn dim_style(h: HighlightStyle) -> HighlightStyle {
    HighlightStyle {
        fg: h.fg.gamma_multiply(CONTEXT_ROW_OPACITY),
        bg: h.bg.gamma_multiply(CONTEXT_ROW_OPACITY),
        ..h
    }
}

/// Dims the span sections of a context row's layout (rule captures, quick labels, ANSI
/// colours); the sections in the row's own `base` format are dimmed already.
fn dim_spans(job: &mut egui::text::LayoutJob, base: &egui::TextFormat) {
    let dim = |c: Color32| {
        if c == Color32::PLACEHOLDER {
            c
        } else {
            c.gamma_multiply(CONTEXT_ROW_OPACITY)
        }
    };
    for section in &mut job.sections {
        let format = &mut section.format;
        if format.color != base.color {
            format.color = dim(format.color);
        }
        if format.background != base.background {
            format.background = dim(format.background);
        }
        if format.underline != base.underline {
            format.underline.color = dim(format.underline.color);
        }
    }
}

/// The rule between two groups of context lines that are not adjacent in the file: a
/// 1 px line along the top edge of the later group's first row, drawn, not a row, with
/// the number of hidden lines on hover.
fn context_separator(
    ui: &Ui,
    x: egui::Rangef,
    y: f32,
    hidden: usize,
    line: usize,
    theme: &CyberTheme,
    lang: Language,
) {
    ui.painter().hline(
        x,
        y,
        Stroke::new(1.0, theme.border_color().gamma_multiply(0.4)),
    );
    let band = egui::Rect::from_x_y_ranges(x, egui::Rangef::new(y - 2.0, y + 2.0));
    ui.interact(
        band,
        ui.scope_id().with(("context_gap", line)),
        egui::Sense::hover(),
    )
    .on_hover_text(t(lang, "context_lines_hidden").replace("{n}", &group_thousands(hidden)));
}

/// Level-palette fallback for a row no user rule matched (user rules keep priority).
fn row_highlight(
    engine: &TailEngine,
    theme: &CyberTheme,
    level_colors: bool,
    line_idx: usize,
    raw_line: &str,
) -> Option<HighlightStyle> {
    engine
        .match_highlight(raw_line)
        .or_else(|| level_fallback(engine, theme, level_colors, line_idx))
}

/// Lays out `text` as sections: `base` for the bytes no span claimed, and per span the
/// rule's colours, the theme's preset for a quick label, or the theme's reading of an
/// ANSI style (drawn over the row's own colours, with underline). Spans are sorted and
/// non-overlapping (see `TailEngine::match_highlight_spans`); ranges past the end of the
/// (possibly capped) text are dropped.
fn span_layout_job(
    text: &str,
    font_id: &egui::FontId,
    base: egui::TextFormat,
    spans: &[HighlightSpan],
    theme: &CyberTheme,
) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    let mut pos = 0;
    for sp in spans {
        let start = sp.start.min(text.len());
        let end = sp.end.min(text.len());
        if start < pos
            || start >= end
            || !text.is_char_boundary(start)
            || !text.is_char_boundary(end)
        {
            continue;
        }
        if start > pos {
            job.append(&text[pos..start], 0.0, base.clone());
        }
        let (fg, bg, italics, underline) = match sp.style {
            SpanStyle::Rule(s) => (s.fg.into(), s.bg.into(), s.italic, false),
            SpanStyle::Label(n) => {
                let (fg, bg) = theme.label_style(n);
                (fg.into(), bg.into(), false, false)
            }
            SpanStyle::Ansi(s) => {
                // The wrapped view leaves the row colour to the painter (placeholder).
                let base_fg = if base.color == Color32::PLACEHOLDER {
                    theme.text_primary()
                } else {
                    base.color.into()
                };
                let (fg, bg) = theme.ansi_colors(&s, base_fg, base.background.into());
                let plain = s.fg.is_none() && !s.bold && !s.dim && !s.inverse && s.bg.is_none();
                let fg = if plain { base.color } else { fg.into() };
                (fg, bg.into(), s.italic || base.italics, s.underline)
            }
            // Automatic tokens change the foreground only.
            SpanStyle::Token(kind) => (
                theme.token_color(kind).into(),
                base.background,
                base.italics,
                false,
            ),
        };
        job.append(
            &text[start..end],
            0.0,
            egui::TextFormat {
                font_id: font_id.clone(),
                color: fg,
                background: bg,
                italics,
                underline: if underline {
                    Stroke::new(
                        1.0,
                        if fg == Color32::PLACEHOLDER {
                            theme.text_primary().into()
                        } else {
                            fg
                        },
                    )
                } else {
                    Stroke::NONE
                },
                ..Default::default()
            },
        );
        pos = end;
    }
    if pos < text.len() {
        job.append(&text[pos..], 0.0, base);
    }
    job
}

/// A row laid out for the wrapped view: its line, galleys and total height.
struct WrappedRow {
    line: usize,
    galley: std::sync::Arc<egui::Galley>,
    /// The expanded JSON payload's tree, laid out, and the tree it shows.
    json: Option<(
        crate::ui::json_view::JsonBlock,
        std::sync::Arc<crate::tail_engine::JsonTreeResult>,
    )>,
    height: f32,
    is_json: bool,
    expanded: bool,
    highlight: Option<HighlightStyle>,
    /// A context line around the filter matches, drawn dimmed.
    dimmed: bool,
    /// The timestamp shown in the time display: its byte range and the text as written.
    time_original: Option<(usize, usize, String)>,
    /// The group this row heads, and the width of its `×N` badge before the text.
    collapsed: Option<CollapsedRow>,
    badge_w: f32,
    /// The column view's fields of the row: the cells drawn on its first line, `galley`
    /// then holding the message (no token outline there).
    cells: Option<std::sync::Arc<crate::fields::RowFields>>,
}

/// Text view in wrap mode: rows soft-wrap at the viewport width and have their own
/// heights, so the viewport is anchored to a row (`engine.wrap_anchor`, see
/// `wrap_layout`) instead of being mapped arithmetically. Only the rows in view are laid
/// out; the scroll bar sees an estimated total height (rows × average row height) and an
/// offset derived from the anchor, which makes its thumb approximate on files with very
/// uneven line lengths while scrolling by line stays exact.
#[allow(clippy::too_many_arguments)]
fn render_wrapped_rows(
    ui: &mut Ui,
    engine: &mut TailEngine,
    theme: &CyberTheme,
    lang: Language,
    font_size: f32,
    row_height: f32,
    show_line_numbers: bool,
    time_delta: Option<u64>,
    show_markers: bool,
    level_colors: bool,
    has_search: bool,
    external_tools: &[ExternalTool],
    columns: Option<&ColumnLayout>,
) -> RowInteractions {
    use std::collections::HashMap;

    let pieces = engine.rotation_pieces();
    let ctx = ui.ctx().clone();
    let font_id = egui::FontId::monospace(font_size);
    let font_row_h = ctx.fonts_mut(|f| f.row_height(&font_id));
    let char_w = ctx.fonts_mut(|f| f.glyph_width(&font_id, '0'));
    let pad = (row_height - font_row_h).max(0.0);
    let rows = engine.visible_line_count();
    if engine.wrap_avg_row_height <= 0.0 {
        engine.wrap_avg_row_height = row_height;
    }
    let span_rules = engine.has_span_rules();

    let mut scroll_area = ScrollArea::vertical().auto_shrink([false, false]);
    let handed = engine.wrap_virtual_offset;
    if let Some(v) = handed {
        scroll_area = scroll_area.vertical_scroll_offset(v);
    }
    engine.requested_scroll_y = None;

    let mut row_click: Option<(usize, egui::Modifiers)> = None;
    let mut toggle_json: Option<(usize, bool)> = None;
    let mut json_fold: Option<(usize, crate::json_tree::Fold)> = None;
    let mut tool_run: Option<(usize, usize)> = None;
    let mut picks = RowMenuPicks::default();
    let mut badge_toggle: Option<usize> = None;
    let mut token_pick: Option<Option<String>> = None;
    let mut char_pick: Option<CharPick> = None;

    let output = scroll_area.show_viewport(ui, |ui, viewport| {
        let origin = ui.max_rect().min;
        let content_w = ui.available_width().max(50.0);
        let vh = viewport.height().max(1.0);
        let top = origin.y + viewport.min.y;
        let left_pad = 4.0;
        let marker_w = if show_markers { char_w * 2.0 } else { 0.0 };
        let num_w = if show_line_numbers { char_w * 9.0 } else { 0.0 };
        let delta_w = if time_delta.is_some() {
            char_w * TIME_DELTA_CHARS
        } else {
            0.0
        };
        let text_x = origin.x + left_pad + marker_w + num_w + delta_w;
        let json_w = char_w * 9.0;
        let text_w = (origin.x + content_w - text_x - left_pad).max(40.0);
        let pretty_font = egui::FontId::monospace(11.0);

        // Rows laid out this frame, keyed by visible row. Heights come from the real
        // wrapped galleys; the layout is capped to `WRAP_LAYOUT_CAP` bytes per row.
        let eng: &TailEngine = engine;
        let mut laid: HashMap<usize, WrappedRow> = HashMap::new();
        let mut measure = |row: usize| -> f32 {
            if let Some(r) = laid.get(&row) {
                return r.height;
            }
            let Some(line) = eng.get_actual_line_idx(row) else {
                return row_height;
            };
            let Some(row_text) = eng.get_row(line) else {
                return row_height;
            };
            let raw: &str = &row_text.line;
            // The column view: a parsed row wraps its message after the field cells.
            let cells = columns
                .zip(eng.field_parser())
                .and_then(|(layout, parser)| {
                    let fields = crate::fields::with_spans(|spans| {
                        crate::fields::row_fields(parser, raw, spans)
                    });
                    fields.shaped.then(|| {
                        let message = fields.message(&layout.keys);
                        (std::sync::Arc::new(fields), message)
                    })
                });
            if let Some((fields, message)) = cells {
                let cells_w: f32 = columns.map_or(0.0, |l| l.widths.iter().sum());
                let (_, active, _) = eng.row_marks(row, line, has_search);
                let highlight = if active {
                    None
                } else {
                    row_highlight(eng, theme, level_colors, line, raw)
                };
                let dimmed = eng.is_context_row(line);
                let format = egui::TextFormat {
                    font_id: font_id.clone(),
                    color: Color32::PLACEHOLDER,
                    italics: highlight.map(|h| h.italic).unwrap_or(false),
                    ..Default::default()
                };
                let spans = cell_spans_with(
                    eng.match_highlight_spans(&message).spans,
                    &message,
                    eng.search_matcher(),
                );
                let mut job =
                    span_layout_job(layout_slice(&message), &font_id, format, &spans, theme);
                job.wrap.max_width = (text_w - cells_w).max(20.0);
                let galley = ctx.fonts_mut(|f| f.layout_job(job));
                let height = galley.size().y.max(font_row_h) + pad;
                laid.insert(
                    row,
                    WrappedRow {
                        line,
                        galley,
                        json: None,
                        height,
                        is_json: false,
                        expanded: false,
                        highlight,
                        dimmed,
                        time_original: None,
                        collapsed: eng.collapsed_row(row),
                        badge_w: 0.0,
                        cells: Some(fields),
                    },
                );
                return height;
            }
            let is_json = TailEngine::is_json_line(raw);
            let expanded = is_json && eng.expanded_json_lines.contains(&line);
            // Search hits keep their own colours; other rows take the span path only when
            // a captures-only rule, a quick label or ANSI colours exist.
            let (hit, active, _) = eng.row_marks(row, line, has_search);
            let is_hit = hit || active;
            let collapsed = eng.collapsed_row(row);
            let badge_w = collapsed.map_or(0.0, |c| {
                char_w * (crate::collapse::badge_text(c.count).chars().count() + 1) as f32
            });
            let spans = if (span_rules || !row_text.ansi.is_empty()) && !is_hit {
                Some(eng.match_row_spans(&row_text))
            } else {
                None
            };
            let highlight = match &spans {
                Some(s) => s
                    .rest
                    .or_else(|| level_fallback(eng, theme, level_colors, line)),
                None => row_highlight(eng, theme, level_colors, line, raw),
            };
            // A context line around the filter matches is drawn dimmed.
            let dimmed = eng.is_context_row(line);
            let highlight = highlight.map(|h| if dimmed { dim_style(h) } else { h });
            let (shown, spans) = row_text.display(spans);
            let (shown, spans, time_original) = display_row_time(eng, shown, spans);
            let format = egui::TextFormat {
                font_id: font_id.clone(),
                color: Color32::PLACEHOLDER,
                italics: highlight.map(|h| h.italic).unwrap_or(false),
                ..Default::default()
            };
            let mut job = match spans.filter(|s| !s.spans.is_empty()) {
                Some(s) => {
                    let mut job = span_layout_job(
                        layout_slice(&shown),
                        &font_id,
                        format.clone(),
                        &s.spans,
                        theme,
                    );
                    if dimmed {
                        dim_spans(&mut job, &format);
                    }
                    job
                }
                None => {
                    egui::text::LayoutJob::single_section(layout_slice(&shown).to_owned(), format)
                }
            };
            job.wrap.max_width =
                (if is_json { text_w - json_w } else { text_w } - badge_w).max(20.0);
            let galley = ctx.fonts_mut(|f| f.layout_job(job));
            let mut height = galley.size().y.max(font_row_h) + pad;
            let json = expanded.then(|| {
                let tree = eng.json_tree(line, raw);
                let open = eng.json_open_nodes(line, &tree);
                let block =
                    crate::ui::json_view::layout(&ctx, theme, lang, &tree, &open, &pretty_font);
                height += block.galley.size().y + 16.0;
                (block, tree)
            });
            laid.insert(
                row,
                WrappedRow {
                    line,
                    galley,
                    json,
                    height,
                    is_json,
                    expanded,
                    highlight,
                    dimmed,
                    time_original,
                    collapsed,
                    badge_w,
                    cells: None,
                },
            );
            height
        };

        // 1. Resolve the anchor: pending request, then the user's scrolling during the
        //    last frame (measured below against the offset handed to the scroll area),
        //    then follow mode.
        let avg = eng.wrap_avg_row_height;
        let prev_offset = eng.wrap_virtual_offset;
        let delta = eng.wrap_scroll_delta;
        let mut anchor = eng.wrap_anchor;
        anchor.row = anchor.row.min(rows.saturating_sub(1));
        let mut at_bottom = eng.wrap_at_bottom;
        if let Some(request) = eng.wrap_request {
            at_bottom = false;
            anchor = match request {
                WrapScroll::Top => WrapAnchor::TOP,
                WrapScroll::Bottom => {
                    at_bottom = true;
                    anchor_to_bottom(rows, vh, &mut measure)
                }
                WrapScroll::Lines(n) => WrapAnchor {
                    row: (anchor.row as i64 + n).clamp(0, rows.saturating_sub(1) as i64) as usize,
                    within: 0.0,
                },
                WrapScroll::Pages(n) => walk_anchor(anchor, n as f32 * vh, rows, &mut measure),
                WrapScroll::CenterLine(line) => {
                    // A line hidden by the filters resolves to the next visible row, one
                    // hidden in a collapsed group to the group's row.
                    anchor_center(eng.row_of_line_or_next(line), rows, vh, &mut measure)
                }
            };
        }
        if delta.abs() > 0.5 {
            at_bottom = false;
            anchor = if delta.abs() > 4.0 * vh {
                // Scroll bar dragged far: jump through the estimate instead of walking.
                let row = (eng.wrap_scroll_abs / avg.max(1.0)).floor();
                WrapAnchor {
                    row: (row.max(0.0) as usize).min(rows.saturating_sub(1)),
                    within: 0.0,
                }
            } else {
                walk_anchor(anchor, delta, rows, &mut measure)
            };
        }
        if eng.follow_tail && at_bottom {
            anchor = anchor_to_bottom(rows, vh, &mut measure);
        }

        // 2. Lay out the rows in view; when they run out before the viewport is full, pull
        //    the last row to the bottom edge instead of leaving a gap.
        let (mut count, mut covered) = fill_from(anchor, rows, vh, &mut measure);
        if covered < vh && anchor.row + count >= rows && anchor != WrapAnchor::TOP {
            anchor = anchor_to_bottom(rows, vh, &mut measure);
            (count, covered) = fill_from(anchor, rows, vh, &mut measure);
        }
        let reached_end = anchor.row + count >= rows && covered <= vh + 0.5;

        // 3. Estimated total height for the scroll bar, refreshed from the rows measured
        //    this frame, and the offset that represents the anchor on that scale.
        let mean = if count > 0 {
            (anchor.row..anchor.row + count)
                .map(|r| laid.get(&r).map(|l| l.height).unwrap_or(row_height))
                .sum::<f32>()
                / count as f32
        } else {
            avg
        };
        let new_avg = if prev_offset.is_none() {
            mean
        } else {
            avg * 0.8 + mean * 0.2
        }
        .max(1.0);
        let total_h = (rows as f32 * new_avg).max(vh);
        let max_offset = (total_h - vh).max(0.0);
        let virtual_offset = if reached_end {
            max_offset
        } else {
            (anchor.row as f32 * new_avg + anchor.within).clamp(0.0, max_offset)
        };
        ui.allocate_rect(
            egui::Rect::from_min_size(origin, egui::vec2(content_w, total_h)),
            egui::Sense::hover(),
        );

        // 4. Paint the rows from the anchor: tints and gutter first, the text galley, the
        //    expanded JSON below it, then the click targets.
        let painter = ui.painter().clone();
        let mut y = top - anchor.within;
        for row in anchor.row..anchor.row + count {
            let Some(r) = laid.get(&row) else {
                continue;
            };
            let line = r.line;
            let row_rect = egui::Rect::from_min_max(
                egui::pos2(origin.x, y),
                egui::pos2(origin.x + content_w, y + r.height),
            );
            paint_piece_start(ui, &pieces, line, row_rect, theme);
            // A collapsed row is marked for the lines it hides too.
            let (matches_search, is_active, is_bookmarked) = eng.row_marks(row, line, has_search);
            let continues = matches_search && eng.search_hit_continues(line);
            let is_selected = eng.is_selected(line);
            let bookmark = BookmarkMark::of_row(eng, row, line);
            if let Some(fill) = row_tint(
                theme,
                matches_search,
                is_active,
                is_selected,
                is_bookmarked,
                continues,
            ) {
                painter.rect_filled(row_rect, 0.0, fill);
            }
            let text_top = y + pad / 2.0;
            if show_markers {
                let (glyph, color) = marker_glyph(
                    theme,
                    matches_search,
                    is_active,
                    bookmark,
                    eng.context_line() == Some(line),
                    continues,
                );
                painter.text(
                    egui::pos2(origin.x + left_pad, text_top),
                    egui::Align2::LEFT_TOP,
                    glyph,
                    font_id.clone(),
                    color,
                );
            }
            if show_line_numbers {
                let num_color = if is_active {
                    theme.accent_color()
                } else {
                    theme.text_dim().gamma_multiply(0.6)
                };
                let chip = merged_source(eng, line);
                let out_of_order = out_of_order_mark(eng, line).is_some();
                let bar = if chip.is_some() {
                    " "
                } else if out_of_order {
                    "↶"
                } else {
                    "│"
                };
                painter.text(
                    egui::pos2(origin.x + left_pad + marker_w, text_top),
                    egui::Align2::LEFT_TOP,
                    format!("{:>6} {bar}", eng.shown_line_number(line)),
                    font_id.clone(),
                    num_color.into(),
                );
                // A merged view: the source chip where the separator is.
                if let Some((src, _)) = chip {
                    painter.text(
                        egui::pos2(origin.x + left_pad + marker_w + char_w * 7.0, text_top),
                        egui::Align2::LEFT_TOP,
                        "▌",
                        font_id.clone(),
                        merged_source_color(src),
                    );
                }
            }
            if let Some((text, color)) =
                time_delta.and_then(|gap_ms| time_delta_cell(eng, row, gap_ms, theme))
            {
                painter.text(
                    egui::pos2(text_x - char_w, text_top),
                    egui::Align2::RIGHT_TOP,
                    text,
                    font_id.clone(),
                    color,
                );
            }
            let (color, text_bg) = if is_active {
                (Color32::BLACK, Some(SEARCH_ACTIVE_BG))
            } else if matches_search && r.cells.is_none() {
                let bg = if continues {
                    SEARCH_CONT_BG
                } else {
                    SEARCH_MATCH_BG
                };
                (Color32::BLACK, Some(bg))
            } else if let Some(hl) = r.highlight {
                (
                    hl.fg.into(),
                    Some(hl.bg).filter(|c| c.a > 0).map(Color32::from),
                )
            } else if r.dimmed {
                (theme.text_dim().into(), None)
            } else {
                (theme.text_primary().into(), None)
            };
            if let Some(c) = r.collapsed {
                let badge = collapse_badge_text(c, theme, font_size);
                painter.text(
                    egui::pos2(text_x, text_top),
                    egui::Align2::LEFT_TOP,
                    badge.text(),
                    font_id.clone(),
                    if c.open {
                        theme.text_dim().into()
                    } else {
                        theme.warn_color().into()
                    },
                );
            }
            let mut text_pos = egui::pos2(
                text_x + r.badge_w + if r.is_json { json_w } else { 0.0 },
                text_top,
            );
            let mut cell_galleys: Vec<CellGalley> = Vec::new();
            if let (Some(fields), Some(layout)) = (&r.cells, columns) {
                let style = CellStyle {
                    font_id: &font_id,
                    row_height: font_row_h,
                    text: color,
                    bg: text_bg,
                    level_colors: level_colors && text_bg.is_none() && r.highlight.is_none(),
                };
                let spans_of = |text: &str| {
                    cell_spans_with(
                        eng.match_highlight_spans(text).spans,
                        text,
                        eng.search_matcher(),
                    )
                };
                cell_galleys = paint_field_cells(
                    ui,
                    &painter,
                    egui::pos2(text_x, text_top),
                    layout,
                    0..layout.keys.len(),
                    0.0,
                    fields,
                    &style,
                    theme,
                    &spans_of,
                );
                text_pos.x = text_x + layout.widths.iter().sum::<f32>();
                cell_galleys.push((
                    r.galley.clone(),
                    text_pos,
                    egui::Rangef::new(text_pos.x, f32::INFINITY),
                ));
            }
            let text_spans = r.cells.is_none();
            if let Some(bg) = text_bg {
                painter.rect_filled(
                    egui::Rect::from_min_size(text_pos, r.galley.size()),
                    0.0,
                    bg,
                );
            }
            painter.galley(text_pos, r.galley.clone(), color);
            if let Some(token) = eng.selection_token().filter(|_| text_spans) {
                outline_token(
                    &painter,
                    &r.galley,
                    text_pos,
                    token,
                    theme.accent_color().into(),
                );
            }
            if let Some((block, tree)) = &r.json {
                let frame = egui::Rect::from_min_size(
                    egui::pos2(text_x, text_top + r.galley.size().y + 4.0),
                    egui::vec2(text_w, block.galley.size().y + 12.0),
                );
                painter.rect(
                    frame,
                    0.0,
                    Color32::from(theme.panel_bg()).linear_multiply(1.3),
                    Stroke::new(1.0_f32, theme.border_color().gamma_multiply(0.4)),
                    egui::StrokeKind::Inside,
                );
                let rect = egui::Rect::from_min_size(
                    frame.min + egui::vec2(6.0, 6.0),
                    egui::vec2(text_w - 12.0, block.galley.size().y),
                );
                painter.with_clip_rect(rect).galley(
                    rect.min,
                    block.galley.clone(),
                    theme.text_primary().into(),
                );
                if let Some(fold) =
                    crate::ui::json_view::interact(ui, rect, block, tree, line, lang)
                {
                    json_fold = Some((line, fold));
                }
            }

            // Row selection: click, Shift+click (range), Ctrl+click (toggle)
            let click = ui.interact(
                row_rect,
                ui.scope_id().with(("row_select", line)),
                egui::Sense::click_and_drag(),
            );
            if click.clicked() {
                row_click = Some((line, ui.input(|i| i.modifiers)));
            }
            // A row drawn as cells: no token picks (the cells' offsets are not the
            // line's), and a character selection inside one cell.
            row_token_clicks(
                ui,
                eng,
                &click,
                || text_spans.then(|| (r.galley.clone(), text_pos)),
                &mut token_pick,
            );
            if let Some(loc) = source_link_pick(ui, &click, || {
                text_spans.then(|| (r.galley.clone(), text_pos))
            }) {
                picks.source = Some((loc, crate::source_links::Target::Editor));
                row_click = None;
            }
            if let Some(pick) =
                row_char_selection(ui, eng.char_selection.as_ref(), &click, line, || {
                    if text_spans {
                        Some((r.galley.clone(), text_pos))
                    } else {
                        cell_for_selection(ui, &cell_galleys, eng.char_selection.as_ref(), line)
                    }
                })
            {
                if click.drag_started() && matches!(pick, CharPick::Set(_)) {
                    row_click = Some((line, egui::Modifiers::NONE));
                }
                char_pick = Some(pick);
            }
            if let Some(sel) = eng.char_selection.as_ref().filter(|sel| sel.line == line) {
                let drawn = if text_spans {
                    Some((r.galley.clone(), text_pos))
                } else {
                    cell_galleys
                        .iter()
                        .find(|(g, _, _)| g.text() == sel.text)
                        .map(|(g, pos, _)| (g.clone(), *pos))
                };
                if let Some((galley, at)) = drawn {
                    paint_char_selection(
                        &painter,
                        &galley,
                        at,
                        sel,
                        ui.visuals().selection.bg_fill.gamma_multiply(0.55),
                        theme.text_primary().into(),
                    );
                }
            }
            row_context_menu(
                &click,
                eng,
                line,
                lang,
                time_delta.map(|_| eng.time_anchor()),
                external_tools,
                &mut tool_run,
                eng.is_filter_active(),
                eng.is_bookmarked(line),
                &mut picks,
            );
            let marker_rect = egui::Rect::from_min_size(
                egui::pos2(origin.x + left_pad, text_top),
                egui::vec2(marker_w, font_row_h),
            );
            if let Some((start, end, original)) = &r.time_original {
                let rect = text_range_rect(&r.galley, text_pos, *start, *end);
                if click.hovered() && ui.rect_contains_pointer(rect) {
                    click.clone().on_hover_text(original);
                }
            }
            note_tooltip(ui, eng, line, marker_rect, click);
            if let Some(gap) = eng.context_gap_above_row(row) {
                context_separator(
                    ui,
                    row_rect.x_range(),
                    row_rect.top(),
                    gap,
                    line,
                    theme,
                    lang,
                );
            }
            // Badge and JSON toggle, registered after the row so they win the click
            if let Some(c) = r.collapsed {
                let badge_rect = egui::Rect::from_min_size(
                    egui::pos2(text_x, text_top),
                    egui::vec2(r.badge_w - char_w, font_row_h),
                );
                let badge = ui
                    .interact(
                        badge_rect,
                        ui.scope_id().with(("collapse_badge", line)),
                        egui::Sense::click(),
                    )
                    .on_hover_text(collapse_badge_tip(eng, c, lang));
                if badge.clicked() {
                    badge_toggle = Some(row);
                }
            }
            if r.is_json {
                let btn_rect = egui::Rect::from_min_size(
                    egui::pos2(text_x + r.badge_w, text_top),
                    egui::vec2(json_w - char_w, font_row_h),
                );
                let tooltip = if r.expanded {
                    t(lang, "json_collapse")
                } else {
                    t(lang, "json_expand")
                };
                let btn = ui
                    .interact(
                        btn_rect,
                        ui.scope_id().with(("wrap_json", line)),
                        egui::Sense::click(),
                    )
                    .on_hover_text(tooltip);
                let label = if r.expanded { "[-] JSON" } else { "[+] JSON" };
                painter.text(
                    btn_rect.min,
                    egui::Align2::LEFT_TOP,
                    label,
                    egui::FontId::monospace((font_size - 2.0).max(9.0)),
                    theme.secondary_accent().into(),
                );
                if btn.clicked() {
                    toggle_json = Some((line, r.expanded));
                }
            }
            y += r.height;
        }

        engine.wrap_anchor = anchor;
        engine.wrap_at_bottom = reached_end;
        engine.wrap_avg_row_height = new_avg;
        engine.wrap_virtual_offset = Some(virtual_offset);
        engine.wrap_request = None;
    });
    // User scrolling this frame: the scroll area started from `handed` (clamped to its
    // range like egui does) and ended on `state.offset`. Applied to the anchor next frame.
    let max_offset = (output.content_size.y - output.inner_rect.height()).max(0.0);
    let ended = output.state.clamped_offset().y;
    engine.wrap_scroll_delta = handed
        .map(|h| ended - h.clamp(0.0, max_offset))
        .unwrap_or(0.0);
    engine.wrap_scroll_abs = ended;
    engine.current_scroll_x = 0.0;
    engine.current_scroll_y = ended;
    if let Some(token) = token_pick {
        engine.toggle_selection_token(token.as_deref());
    }
    match char_pick {
        Some(CharPick::Set(sel)) => engine.char_selection = Some(sel),
        Some(CharPick::Clear) => engine.char_selection = None,
        None => {}
    }
    if let Some(row) = badge_toggle {
        engine.toggle_collapsed_row(row);
    }
    apply_json_fold(engine, json_fold, lang);
    picks.apply(ui, engine);
    (row_click, toggle_json, tool_run)
}

/// Applies a fold picked in an expanded JSON row's tree; "expand all" cut short says so.
fn apply_json_fold(
    engine: &mut TailEngine,
    fold: Option<(usize, crate::json_tree::Fold)>,
    lang: Language,
) {
    if let Some((line, fold)) = fold {
        if engine.json_fold(line, fold) {
            engine.view_notice = Some(t(lang, "json_cut").to_string());
        }
    }
}

fn render_hex_stream(
    ui: &mut Ui,
    engine: &mut TailEngine,
    theme: &CyberTheme,
    lang: Language,
    font_size: f32,
) {
    let has_search = !engine.last_searched_query.is_empty();
    let active_byte = engine.current_search_byte();
    let file_size = engine.file_size as usize;
    if file_size == 0 {
        ui.centered_and_justified(|ui| {
            ui.label(
                RichText::new(t(lang, "file_empty"))
                    .monospace()
                    .color(theme.text_dim()),
            );
        });
        return;
    }

    let bytes_per_row = engine.hex_columns.max(8);
    let total_rows = engine.total_hex_rows(bytes_per_row);
    let font_id = egui::FontId::monospace(font_size);
    let row_height = ui.ctx().fonts_mut(|f| f.row_height(&font_id));

    // Dynamic Hex column header
    let offset_header = "OFFSET    ";
    let mut hex_header = String::with_capacity(bytes_per_row * 3 + 8);
    for i in 0..bytes_per_row {
        use std::fmt::Write;
        let _ = write!(&mut hex_header, "{:02X} ", i);
        if (i + 1) % 8 == 0 && (i + 1) < bytes_per_row {
            hex_header.push(' ');
        }
    }
    let mut ascii_header = String::with_capacity(bytes_per_row + 2);
    ascii_header.push('|');
    for _ in 0..bytes_per_row {
        ascii_header.push('.');
    }
    ascii_header.push('|');

    // Ensure max_detected_width accommodates full hex line so horizontal scroll works
    let total_chars = offset_header.len() + hex_header.len() + ascii_header.len();
    let expected_hex_width = (total_chars as f32) * (font_size * 0.65) + 60.0;
    if engine.max_detected_width < expected_hex_width {
        engine.max_detected_width = expected_hex_width;
    }

    let header_height = row_height + 4.0;
    let scroll_content_width = engine.max_detected_width.max(HORIZONTAL_SCROLL_EXTENT);
    ScrollArea::horizontal()
        .id_salt("hex_header_scroll")
        .auto_shrink([false, true])
        .max_height(header_height)
        .horizontal_scroll_offset(engine.current_scroll_x)
        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
        .show(ui, |ui| {
            ui.set_min_width(scroll_content_width);
            ui.horizontal(|ui| {
                if has_search {
                    // Keep the header aligned with the marker column of the rows
                    search_marker_label(
                        ui,
                        theme,
                        font_size,
                        false,
                        false,
                        BookmarkMark::None,
                        false,
                        false,
                    );
                }
                ui.label(
                    RichText::new(offset_header)
                        .monospace()
                        .size(font_size)
                        .color(theme.accent_color())
                        .strong(),
                );
                ui.label(
                    RichText::new(&hex_header)
                        .monospace()
                        .size(font_size)
                        .color(theme.accent_color())
                        .strong(),
                );
                ui.label(
                    RichText::new(&ascii_header)
                        .monospace()
                        .size(font_size)
                        .color(theme.accent_color())
                        .strong(),
                );
            });
        });
    ui.separator();

    let mut scroll_to_byte = engine.scroll_to_byte;
    let mut max_row_natural_width = 0.0_f32;
    let mut scroll_area = ScrollArea::both()
        .id_salt("hex_rows_scroll")
        .auto_shrink([false, false])
        .stick_to_bottom(engine.follow_tail);

    if let Some(x) = engine.requested_scroll_x.take() {
        scroll_area = scroll_area.horizontal_scroll_offset(x);
    }
    if let Some(y) = engine.requested_scroll_y.take() {
        scroll_area = scroll_area.vertical_scroll_offset(y);
    }

    let scroll_output = scroll_area.show_rows(ui, row_height, total_rows, |ui, row_range| {
        ui.set_min_width(scroll_content_width);
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
        ui.spacing_mut().item_spacing.y = 0.0;
        for row_idx in row_range {
            let offset = row_idx * bytes_per_row;
            let chunk = match engine.get_bytes(offset, bytes_per_row) {
                Some(b) => b,
                None => continue,
            };

            // Search state of this row: any byte hit overlapping it, and whether the current hit is here
            let row_end = offset + chunk.len();
            let matches_search = has_search && engine.hex_row_matches(offset, row_end);
            let is_active_search = matches_search
                && active_byte
                    .map(|(off, len)| off < row_end && off + len > offset)
                    .unwrap_or(false);

            let row_bg = ui.painter().add(egui::Shape::Noop);
            let row_resp = ui
                .horizontal(|ui| {
                    if has_search {
                        search_marker_label(
                            ui,
                            theme,
                            font_size,
                            matches_search,
                            is_active_search,
                            BookmarkMark::None,
                            false,
                            false,
                        );
                    }

                    // Offset label (8 uppercase hex digits)
                    ui.label(
                        RichText::new(format!("{:08X}  ", offset))
                            .monospace()
                            .size(font_size)
                            .color(theme.text_dim().gamma_multiply(0.75)),
                    );

                    // Format hex bytes in groups of 8
                    let mut hex_str = String::with_capacity(bytes_per_row * 3 + 8);
                    for i in 0..bytes_per_row {
                        if i > 0 && i % 8 == 0 {
                            hex_str.push(' ');
                        }
                        if i < chunk.len() {
                            use std::fmt::Write;
                            let _ = write!(&mut hex_str, "{:02X} ", chunk[i]);
                        } else {
                            hex_str.push_str("   ");
                        }
                    }

                    // Format ASCII representation
                    let mut ascii_str = String::with_capacity(bytes_per_row + 4);
                    ascii_str.push('|');
                    for &b in &chunk {
                        if (0x20..=0x7E).contains(&b) {
                            ascii_str.push(b as char);
                        } else {
                            ascii_str.push('·');
                        }
                    }
                    for _ in chunk.len()..bytes_per_row {
                        ascii_str.push(' ');
                    }
                    ascii_str.push('|');

                    let mut hex_text = RichText::new(hex_str).monospace().size(font_size);
                    let mut ascii_text = RichText::new(ascii_str).monospace().size(font_size);

                    if is_active_search {
                        hex_text = hex_text
                            .color(Color32::BLACK)
                            .background_color(SEARCH_ACTIVE_BG)
                            .strong();
                        ascii_text = ascii_text
                            .color(Color32::BLACK)
                            .background_color(SEARCH_ACTIVE_BG)
                            .strong();
                    } else if matches_search {
                        hex_text = hex_text
                            .color(Color32::BLACK)
                            .background_color(SEARCH_MATCH_BG);
                        ascii_text = ascii_text
                            .color(Color32::BLACK)
                            .background_color(SEARCH_MATCH_BG);
                    } else {
                        hex_text = hex_text.color(theme.text_primary());
                        ascii_text = ascii_text.color(theme.secondary_accent());
                    }

                    ui.label(hex_text);
                    ui.label(ascii_text);
                })
                .response;
            max_row_natural_width = max_row_natural_width.max(row_resp.rect.width());
            paint_search_row_background(
                ui,
                row_bg,
                row_resp.rect,
                theme,
                matches_search,
                is_active_search,
                false,
                false,
                false,
            );

            if is_active_search
                && scroll_to_byte
                    .map(|b| b >= offset && b < row_end)
                    .unwrap_or(false)
            {
                row_resp.scroll_to_me(Some(egui::Align::Center));
                scroll_to_byte = None;
            }
        }
    });
    engine.scroll_to_byte = scroll_to_byte;
    if max_row_natural_width > engine.max_detected_width {
        engine.max_detected_width = max_row_natural_width;
    }
    engine.current_scroll_x = scroll_output.state.clamped_offset().x;
    engine.current_scroll_y = scroll_output.state.clamped_offset().y;
    engine.hex_top_offset = (scroll_output.state.clamped_offset().y / row_height.max(1.0)) as u64
        * bytes_per_row as u64;
}

/// The ASM view: rows decoded from `engine.asm.top`, as many as the area holds, drawn
/// straight with the painter (address, section, bytes, instruction). The wheel, the
/// arrows and the pages move by rows; the bar on the right maps the offset over the file
/// size. A click selects a row, Shift + click extends; follow keeps the end of the file
/// on the last row.
fn render_asm_stream(
    ui: &mut Ui,
    engine: &mut TailEngine,
    theme: &CyberTheme,
    lang: Language,
    font_size: f32,
    keys: bool,
) {
    let size = engine.file_size;
    if size == 0 {
        ui.centered_and_justified(|ui| {
            ui.label(
                RichText::new(t(lang, "file_empty"))
                    .monospace()
                    .color(theme.text_dim()),
            );
        });
        return;
    }
    let font_id = egui::FontId::monospace(font_size);
    let (row_height, char_width) = ui
        .ctx()
        .fonts_mut(|f| (f.row_height(&font_id), f.glyph_width(&font_id, '0')));
    let (rect, response) =
        ui.allocate_exact_size(ui.available_size(), egui::Sense::click_and_drag());
    let bar = egui::Rect::from_min_max(egui::pos2(rect.right() - 10.0, rect.top()), rect.max);
    let rows_fit = ((rect.height() / row_height).floor() as usize).max(1);
    let memory_id = egui::Id::unique("asm_view").with(&engine.path);

    // Movement: a search hit or go to first, then the keys, the wheel and the bar.
    if let Some(target) = engine.scroll_to_byte.take() {
        engine.asm.top = (target as u64).min(size - 1);
        engine.follow_tail = false;
    }
    let mut step: isize = 0;
    if keys {
        ui.input(|i| {
            if i.key_pressed(egui::Key::ArrowUp) {
                step -= 1;
            }
            if i.key_pressed(egui::Key::ArrowDown) {
                step += 1;
            }
            if i.key_pressed(egui::Key::PageUp) {
                step -= rows_fit as isize;
            }
            if i.key_pressed(egui::Key::PageDown) {
                step += rows_fit as isize;
            }
            if i.modifiers.ctrl && i.key_pressed(egui::Key::Home) {
                engine.asm.top = 0;
                engine.follow_tail = false;
            }
            if i.modifiers.ctrl && i.key_pressed(egui::Key::End) {
                engine.follow_tail = true;
            }
        });
    }
    if response.hovered() {
        let wheel = ui.input(|i| i.smooth_scroll_delta.y);
        if wheel != 0.0 {
            let rest: f32 = ui.data(|d| d.get_temp(memory_id)).unwrap_or(0.0);
            let total = rest - wheel / row_height;
            let whole = total.trunc();
            ui.data_mut(|d| d.insert_temp(memory_id, total - whole));
            step += whole as isize;
        }
    }
    if step != 0 {
        engine.follow_tail = false;
        engine.asm_scroll(step);
    }
    let bar_response = ui.interact(bar, memory_id.with("bar"), egui::Sense::click_and_drag());
    if let Some(pos) = bar_response
        .interact_pointer_pos()
        .filter(|_| bar_response.dragged() || bar_response.clicked())
    {
        let frac = ((pos.y - bar.top()) / bar.height()).clamp(0.0, 1.0) as f64;
        engine.follow_tail = false;
        engine.asm_seek((frac * size as f64) as u64);
    }
    if engine.follow_tail {
        engine.asm_bottom(rows_fit);
    }

    let rows = engine.asm_rows(rows_fit);
    let wide = rows.iter().any(|r| r.address > u32::MAX as u64);
    let address_chars = if wide { 16 } else { 8 };
    let section_chars = 10;
    let bytes_chars = 3 * 10;
    let has_search = !engine.last_searched_query.is_empty();
    let active = engine.current_search_byte();
    let selection = engine.asm.selection.map(|(a, b)| (a.min(b), a.max(b)));

    // A click selects the row under the pointer; Shift extends from the first one.
    if response.clicked() {
        if let Some(pos) = response.interact_pointer_pos() {
            let index = ((pos.y - rect.top()) / row_height) as usize;
            if let Some(row) = rows.get(index) {
                let shift = ui.input(|i| i.modifiers.shift);
                engine.asm.selection = match engine.asm.selection {
                    Some((anchor, _)) if shift => Some((anchor, row.offset)),
                    _ => Some((row.offset, row.offset)),
                };
                engine.follow_tail = false;
            }
        }
    }

    let painter = ui.painter_at(rect);
    let dim = Color32::from(theme.text_dim());
    let primary = Color32::from(theme.text_primary());
    let bytes_color = Color32::from(theme.secondary_accent());
    let accent = Color32::from(theme.accent_color());
    let data_color = Color32::from(theme.warn_color());
    for (i, row) in rows.iter().enumerate() {
        let y = rect.top() + i as f32 * row_height;
        let row_rect = egui::Rect::from_min_size(
            egui::pos2(rect.left(), y),
            egui::vec2(rect.width() - bar.width(), row_height),
        );
        let end = row.offset + row.bytes.len() as u64;
        let hit = has_search && engine.hex_row_matches(row.offset as usize, end as usize);
        let current = hit
            && active
                .is_some_and(|(off, len)| (off as u64) < end && (off + len) as u64 > row.offset);
        let selected = selection.is_some_and(|(a, b)| row.offset >= a && row.offset <= b);
        if let Some(fill) = row_tint(theme, hit, current, selected, false, false) {
            painter.rect_filled(row_rect, 0.0, fill);
        }
        let mut x = rect.left() + 4.0;
        let mut text = |s: &str, color: Color32, chars: usize| {
            painter.text(
                egui::pos2(x, y),
                egui::Align2::LEFT_TOP,
                s,
                font_id.clone(),
                color,
            );
            x += (chars as f32 + 2.0) * char_width;
        };
        let text_color = if hit { Color32::BLACK } else { primary };
        text(
            &format!("{:0width$X}", row.address, width = address_chars),
            if hit { Color32::BLACK } else { dim },
            address_chars,
        );
        text(row.section.as_deref().unwrap_or(""), accent, section_chars);
        let mut bytes = crate::disasm::hex_bytes(&row.bytes);
        if bytes.len() > bytes_chars {
            bytes.truncate(bytes_chars - 1);
            bytes.push('…');
        }
        text(
            &bytes,
            if hit { Color32::BLACK } else { bytes_color },
            bytes_chars,
        );
        // The mnemonic in the text colour, its operands in the accent.
        let (mnemonic, operands) = row.text.split_once(' ').unwrap_or((&row.text, ""));
        if row.data || hit {
            text(
                &row.text,
                if hit { text_color } else { data_color },
                row.text.len(),
            );
        } else {
            text(mnemonic, text_color, mnemonic.chars().count().max(6) - 1);
            text(operands, accent, operands.len());
        }
    }

    // The bar: the screen's place in the file.
    painter.rect_filled(
        bar,
        2.0,
        Color32::from(theme.text_dim()).gamma_multiply(0.15),
    );
    let shown = rows
        .last()
        .map_or(0, |r| r.offset + r.bytes.len() as u64 - engine.asm.top);
    let thumb_h = (bar.height() * shown as f32 / size as f32).clamp(12.0, bar.height());
    let thumb_y = bar.top() + (bar.height() - thumb_h) * (engine.asm.top as f32 / size as f32);
    painter.rect_filled(
        egui::Rect::from_min_size(
            egui::pos2(bar.left() + 2.0, thumb_y),
            egui::vec2(6.0, thumb_h),
        ),
        3.0,
        accent.gamma_multiply(0.6),
    );
}

/// Which term list of a stream a control edits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TermSide {
    Include,
    Exclude,
}

impl TermSide {
    fn terms(self, engine: &TailEngine) -> &[String] {
        match self {
            TermSide::Include => engine.include_terms(),
            TermSide::Exclude => engine.exclude_terms(),
        }
    }

    fn invalid(self, engine: &TailEngine, row: usize) -> bool {
        match self {
            TermSide::Include => engine.include_term_invalid(row),
            TermSide::Exclude => engine.exclude_term_invalid(row),
        }
    }

    /// The field term row `row` reads as, if any.
    fn field(self, engine: &TailEngine, row: usize) -> Option<&crate::fields::FieldTerm> {
        match self {
            TermSide::Include => engine.include_term_field(row),
            TermSide::Exclude => engine.exclude_term_field(row),
        }
    }

    /// Replaces this side's rows, keeping the other side.
    fn set(self, engine: &mut TailEngine, rows: Vec<String>) {
        let (include, exclude) = match self {
            TermSide::Include => (rows, engine.exclude_terms().to_vec()),
            TermSide::Exclude => (engine.include_terms().to_vec(), rows),
        };
        engine.set_filter_terms(include, exclude);
    }

    /// Row list header: include terms are ANDed, exclude terms ORed.
    fn heading_key(self) -> &'static str {
        match self {
            TermSide::Include => "filter_terms_all_of",
            TermSide::Exclude => "filter_terms_none_of",
        }
    }
}

/// The colours of the sources of a merged view, in order (then round again).
const MERGED_SOURCE_COLORS: [Color32; 8] = [
    Color32::from_rgb(0, 200, 255),
    Color32::from_rgb(255, 120, 200),
    Color32::from_rgb(120, 220, 90),
    Color32::from_rgb(255, 170, 40),
    Color32::from_rgb(170, 130, 255),
    Color32::from_rgb(255, 90, 90),
    Color32::from_rgb(60, 200, 170),
    Color32::from_rgb(220, 220, 80),
];

/// The chip colour of source `i` of a merged view.
/// The jump back of line `idx` when it is out of order and marked (not when the whole
/// log goes backwards: the stream bar says that once).
fn out_of_order_mark(engine: &TailEngine, idx: usize) -> Option<i64> {
    if engine.timestamps_go_backwards() {
        return None;
    }
    engine.out_of_order_jump(idx)
}

/// The legend of the fields plotted over the histogram: `━ key` in its colour, the scale,
/// what each bucket shows (a menu: avg / max / min / p95) and `✖` to remove it.
fn render_plot_legend(ui: &mut Ui, engine: &mut TailEngine, theme: &CyberTheme, lang: Language) {
    if engine.plots().is_empty() {
        return;
    }
    let mut remove: Option<String> = None;
    let mut stat: Option<(String, crate::plot::PlotStat)> = None;
    let specs = engine.plots().to_vec();
    ui.horizontal_wrapped(|ui| {
        for (i, spec) in specs.iter().enumerate() {
            let series = engine
                .plot
                .as_ref()
                .and_then(|p| p.series.iter().find(|s| s.spec.key == spec.key));
            let color = crate::ui::timeline_strip::plot_color(i);
            ui.label(
                RichText::new(format!("━ {}", spec.key))
                    .monospace()
                    .size(11.0)
                    .color(color),
            );
            egui::ComboBox::from_id_salt(("plot_stat", engine.path.clone(), &spec.key))
                .selected_text(RichText::new(spec.stat.name()).monospace().size(11.0))
                .width(52.0)
                .show_ui(ui, |ui| {
                    for s in crate::plot::PlotStat::ALL {
                        if ui.selectable_label(s == spec.stat, s.name()).clicked() {
                            stat = Some((spec.key.clone(), s));
                        }
                    }
                })
                .response
                .on_hover_text(t(lang, "plot_stat_tip"));
            if let Some(series) = series {
                let mut notes = Vec::new();
                if series.mixed() {
                    notes.push(t(lang, "plot_mixed").to_string());
                }
                if series.skipped > 0 {
                    notes.push(t(lang, "plot_skipped").replace("{0}", &series.skipped.to_string()));
                }
                if series.is_empty() && !engine.plot.as_ref().is_some_and(|p| p.running()) {
                    notes.push(t(lang, "plot_no_values").to_string());
                }
                if !notes.is_empty() {
                    ui.label(
                        RichText::new(format!("ⓘ {}", notes.join(" · ")))
                            .size(10.5)
                            .color(theme.text_dim()),
                    );
                }
            }
            if ui
                .small_button("✖")
                .on_hover_text(t(lang, "plot_remove"))
                .clicked()
            {
                remove = Some(spec.key.clone());
            }
            ui.add_space(8.0);
        }
        if let Some(p) = engine.plot.as_ref().filter(|p| p.running()) {
            ui.label(
                RichText::new(format!("⏳ {:.0}%", p.progress * 100.0))
                    .size(10.5)
                    .color(theme.text_dim()),
            );
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(200));
        }
    });
    if let Some(key) = remove {
        engine.remove_plot(&key);
    }
    if let Some((key, s)) = stat {
        engine.set_plot_stat(&key, s);
    }
}

/// The stream bar's pattern filter chip: `⧉ N patterns`, the patterns in its tooltip
/// (`+` shown, `−` hidden), a click opens the Patterns tab, `✖` clears the filter.
fn render_pattern_chip(ui: &mut Ui, engine: &mut TailEngine, theme: &CyberTheme, lang: Language) {
    let Some(f) = engine.pattern_filter() else {
        return;
    };
    let mut tip = t(lang, "patterns_chip_tip").to_string();
    for (sign, ids) in [("+", &f.include), ("−", &f.exclude)] {
        for &id in ids.iter().take(20) {
            if let Some(tpl) = f.drain.template(id) {
                tip.push_str(&format!("\n{sign} {}", tpl.text()));
            }
        }
    }
    let text = format!(
        "⧉ {}",
        t(lang, "patterns_chip").replace("{0}", &f.len().to_string())
    );
    let chip = ui
        .button(
            RichText::new(text)
                .monospace()
                .size(11.0)
                .color(theme.accent_color()),
        )
        .on_hover_text(tip);
    if chip.clicked() {
        engine.patterns_request = true;
    }
    if ui
        .small_button("✖")
        .on_hover_text(t(lang, "patterns_clear"))
        .clicked()
    {
        engine.set_pattern_filter(Vec::new(), Vec::new());
    }
}

/// The stream bar's out-of-order chip: `↶ N out of order` (click: next, right-click:
/// previous), or the notice that the timestamps go backwards.
fn render_out_of_order_chip(
    ui: &mut Ui,
    engine: &mut TailEngine,
    theme: &CyberTheme,
    lang: Language,
) {
    let count = engine.out_of_order_count();
    if count == 0 {
        return;
    }
    if engine.timestamps_go_backwards() {
        ui.label(
            RichText::new(format!("⇅ {}", t(lang, "ooo_backwards")))
                .monospace()
                .size(11.0)
                .color(theme.warn_color()),
        );
        return;
    }
    let text = format!(
        "↶ {}",
        t(lang, "ooo_count").replace("{0}", &count.to_string())
    );
    let response = ui
        .button(
            RichText::new(text)
                .monospace()
                .size(11.0)
                .color(theme.warn_color()),
        )
        .on_hover_text(t(lang, "ooo_tip"));
    if response.clicked() {
        engine.walk_out_of_order(true);
    } else if response.secondary_clicked() {
        engine.walk_out_of_order(false);
    }
}

fn merged_source_color(i: usize) -> Color32 {
    MERGED_SOURCE_COLORS[i % MERGED_SOURCE_COLORS.len()]
}

/// The source of line `idx` of a merged view: its index and short name.
fn merged_source(engine: &TailEngine, idx: usize) -> Option<(usize, String)> {
    let merged = engine.merged.as_ref()?;
    let (src, _) = merged.source_of(idx)?;
    Some((src, merged.sources.get(src)?.name.clone()))
}

/// The `ƒ` badge of a term that reads as a field term, its key, operator and values in
/// the tooltip.
fn field_term_badge(
    ui: &mut Ui,
    theme: &CyberTheme,
    lang: Language,
    field: &crate::fields::FieldTerm,
) {
    ui.label(
        RichText::new("ƒ")
            .monospace()
            .strong()
            .color(theme.secondary_accent()),
    )
    .on_hover_text(format!(
        "{}\n{}",
        t(lang, "field_term_tip"),
        field.describe()
    ));
}

/// The `+N` badge of a stream bar filter field (further terms active, listed in its
/// tooltip) and the `+` button that adds a term row and opens the Filters window on it.
fn extra_terms_controls(
    ui: &mut Ui,
    engine: &mut TailEngine,
    theme: &CyberTheme,
    lang: Language,
    side: TermSide,
    events: &mut PresetEvents,
) {
    let extra = match side {
        TermSide::Include => engine.extra_include_terms(),
        TermSide::Exclude => engine.extra_exclude_terms(),
    };
    // The term in the field reads as a field term: marked, with what it compares.
    if let Some(field) = side.field(engine, 0) {
        field_term_badge(ui, theme, lang, field);
    }
    if extra > 0 {
        let list: Vec<String> = side
            .terms(engine)
            .iter()
            .skip(1)
            .filter(|t| !t.is_empty())
            .map(|t| format!("• {t}"))
            .collect();
        let color = match side {
            TermSide::Include => theme.accent_color(),
            TermSide::Exclude => theme.warn_color(),
        };
        ui.label(
            RichText::new(format!("+{extra}"))
                .monospace()
                .size(11.0)
                .strong()
                .color(color),
        )
        .on_hover_text(format!(
            "{}\n{}:\n{}",
            t(lang, "filter_extra_terms_tip"),
            t(lang, side.heading_key()),
            list.join("\n")
        ));
    }
    if ui
        .small_button("+")
        .on_hover_text(t(lang, "filter_add_term_tip"))
        .clicked()
    {
        let mut rows = side.terms(engine).to_vec();
        if rows.is_empty() {
            rows.push(String::new());
        }
        if rows.len() < MAX_FILTER_TERMS && rows.last().is_some_and(|r| !r.is_empty()) {
            rows.push(String::new());
        }
        side.set(engine, rows);
        events.open_filters = Some(engine.path.clone());
    }
}

/// `🌐` in the stream bar while the global filter applies to this stream, its terms in
/// the tooltip, so a condition set outside the stream is never invisible.
fn render_global_filter_badge(
    ui: &mut Ui,
    engine: &TailEngine,
    theme: &CyberTheme,
    lang: Language,
) {
    if let Some(global) = engine.global_filter() {
        ui.label(
            RichText::new("🌐")
                .monospace()
                .strong()
                .color(theme.accent_color()),
        )
        .on_hover_text(format!(
            "{}
{}",
            t(lang, "global_filter_badge_tip"),
            global_terms_text(global)
        ));
    }
}

/// The terms of a compiled global filter, `+term` for an include and `-term` for an
/// exclude, one per line; its expression first as `ƒx …`.
pub fn global_terms_text(global: &crate::scan_job::FilterSpec) -> String {
    let side = |terms: &[crate::scan_job::FilterTerm], sign: char| -> Vec<String> {
        terms
            .iter()
            .filter(|t| !t.text.is_empty())
            .map(|t| format!("{sign}{}", t.text))
            .collect()
    };
    let mut lines: Vec<String> = global
        .expr
        .iter()
        .map(|e| format!("ƒx {}", e.text))
        .collect();
    lines.extend(side(&global.include, '+'));
    lines.extend(side(&global.exclude, '-'));
    lines.join("\n")
}

/// The `Presets ▾` drop-down of the stream bar: shows the preset the stream equals
/// (`name *` once edited after applying it) and applies, saves, updates and manages them.
fn render_presets_menu(
    ui: &mut Ui,
    engine: &mut TailEngine,
    presets: &mut [FilterPreset],
    events: &mut PresetEvents,
    theme: &CyberTheme,
    lang: Language,
) {
    let label = crate::filter_preset::preset_label(presets, engine);
    let (text, modified) = match label {
        PresetLabel::None => (
            RichText::new(format!("{} ▾", t(lang, "presets")))
                .monospace()
                .size(11.0)
                .color(theme.text_dim()),
            None,
        ),
        PresetLabel::Matches(name) => (
            RichText::new(format!("{name} ▾"))
                .monospace()
                .size(11.0)
                .strong()
                .color(theme.accent_color()),
            None,
        ),
        PresetLabel::Modified(name) => (
            RichText::new(format!("{name} * ▾"))
                .monospace()
                .size(11.0)
                .strong()
                .color(theme.warn_color()),
            Some(name.to_string()),
        ),
    };
    let current = match label {
        PresetLabel::Matches(name) => Some(name.to_string()),
        _ => None,
    };
    let mut apply: Option<usize> = None;
    let mut apply_all: Option<usize> = None;
    let mut pin: Option<usize> = None;
    let mut save = false;
    let mut update = false;
    let order = crate::filter_preset::display_order(presets);
    ui.menu_button(text, |ui| {
        ui.set_min_width(240.0);
        if presets.is_empty() {
            ui.label(
                RichText::new(t(lang, "presets_none"))
                    .monospace()
                    .small()
                    .color(theme.text_dim()),
            );
        }
        for &i in &order {
            let preset = &presets[i];
            ui.horizontal(|ui| {
                // Pinned presets come first; the pin toggles it.
                let pin_text = RichText::new("📌").monospace().size(11.0);
                let pin_text = if preset.pinned {
                    pin_text.color(theme.accent_color())
                } else {
                    pin_text.color(theme.text_dim())
                };
                if ui
                    .small_button(pin_text)
                    .on_hover_text(t(lang, "preset_pin_tip"))
                    .clicked()
                {
                    pin = Some(i);
                }
                let selected = current.as_deref() == Some(preset.name.as_str());
                if ui
                    .selectable_label(selected, RichText::new(&preset.name).monospace())
                    .on_hover_text(preset_summary(&preset.state, lang))
                    .clicked()
                {
                    apply = Some(i);
                    ui.close();
                }
                if ui
                    .small_button(t(lang, "preset_apply_all"))
                    .on_hover_text(t(lang, "preset_apply_all_tip"))
                    .clicked()
                {
                    apply_all = Some(i);
                    ui.close();
                }
            });
        }
        ui.separator();
        if ui
            .button(RichText::new(format!("💾 {}", t(lang, "preset_save_current"))).monospace())
            .clicked()
        {
            save = true;
            ui.close();
        }
        if let Some(name) = &modified {
            if ui
                .button(
                    RichText::new(format!(
                        "⟳ {}",
                        t(lang, "preset_update").replace("{name}", name)
                    ))
                    .monospace(),
                )
                .clicked()
            {
                update = true;
                ui.close();
            }
        }
        if ui
            .button(RichText::new(format!("⚙ {}", t(lang, "preset_manage"))).monospace())
            .clicked()
        {
            events.open_filters = Some(engine.path.clone());
            ui.close();
        }
    })
    .response
    .on_hover_text(t(lang, "presets_tip"));

    if let Some(i) = pin {
        presets[i].pinned = !presets[i].pinned;
        events.changed = true;
    }
    if let Some(i) = apply {
        presets[i].apply_to(engine);
        crate::filter_preset::mark_used(presets, i);
        events.changed = true;
    }
    if let Some(i) = apply_all {
        crate::filter_preset::mark_used(presets, i);
        events.changed = true;
        events.apply_to_all = Some(presets[i].clone());
    }
    if save {
        let draft = PresetSaveDraft {
            name: current.or(modified.clone()).unwrap_or_default(),
            with_time: engine.is_time_filtered(),
        };
        ui.ctx()
            .data_mut(|d| d.insert_temp(preset_save_id(engine), draft));
    }
    if update {
        if let Some(i) = modified
            .as_deref()
            .and_then(|name| crate::filter_preset::find(presets, name))
        {
            let with_time = presets[i].state.time.is_some();
            presets[i].state = FilterState::of_engine(engine, with_time);
            events.changed = true;
        }
    }
}

/// One-line description of a preset for its tooltip: terms, level and time range.
fn preset_summary(state: &FilterState, lang: Language) -> String {
    let mut parts = Vec::new();
    if !state.include.is_empty() {
        parts.push(format!(
            "{}: {}",
            t(lang, "filter_terms_all_of"),
            state.include.join(", ")
        ));
    }
    if !state.exclude.is_empty() {
        parts.push(format!(
            "{}: {}",
            t(lang, "filter_terms_none_of"),
            state.exclude.join(", ")
        ));
    }
    if state.min_level != LogLevel::Unknown {
        parts.push(format!("≥ {}", state.min_level.name()));
    }
    if let Some((from, to)) = &state.time {
        parts.push(format!("🕘 {from} → {to}"));
    }
    parts.join("\n")
}

/// State of the "save current as preset" dialog of one stream, kept in egui's memory
/// while the dialog is open.
#[derive(Debug, Clone, Default)]
struct PresetSaveDraft {
    name: String,
    with_time: bool,
}

fn preset_save_id(engine: &TailEngine) -> egui::Id {
    egui::Id::unique("preset_save").with(&engine.path)
}

/// The save dialog opened from the presets menu: a name, whether the time range goes
/// in, and a warning with an "Overwrite" button when the name is taken.
fn render_preset_save_dialog(
    ctx: &egui::Context,
    engine: &mut TailEngine,
    presets: &mut Vec<FilterPreset>,
    events: &mut PresetEvents,
    theme: &CyberTheme,
    lang: Language,
) {
    let id = preset_save_id(engine);
    let Some(mut draft) = ctx.data(|d| d.get_temp::<PresetSaveDraft>(id)) else {
        return;
    };
    let mut close = false;
    let modal = egui::Modal::new(id.with("modal")).show(ctx, |ui| {
        ui.set_width(320.0);
        ui.heading(
            RichText::new(format!("💾 {}", t(lang, "preset_save_title")))
                .monospace()
                .color(theme.accent_color()),
        );
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new(format!("{}:", t(lang, "preset_name"))).monospace());
            ui.add(egui::TextEdit::singleline(&mut draft.name).desired_width(200.0))
                .request_focus();
        });
        ui.checkbox(&mut draft.with_time, t(lang, "preset_include_time"));
        let name = draft.name.trim().to_string();
        let taken = crate::filter_preset::find(presets, &name).is_some();
        if taken {
            ui.label(
                RichText::new(format!("⚠ {}", t(lang, "preset_exists")))
                    .monospace()
                    .size(11.0)
                    .color(theme.warn_color()),
            );
        }
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            let save_label = if taken {
                t(lang, "preset_overwrite")
            } else {
                t(lang, "preset_save")
            };
            let enter = ui.input(|i| i.key_pressed(egui::Key::Enter));
            if ui
                .add_enabled(!name.is_empty(), egui::Button::new(save_label))
                .on_disabled_hover_text(t(lang, "preset_name_required"))
                .clicked()
                || (enter && !name.is_empty() && !taken)
            {
                let preset = FilterPreset {
                    pinned: false,
                    last_used: 0,
                    name: name.clone(),
                    state: FilterState::of_engine(engine, draft.with_time),
                };
                crate::filter_preset::upsert(presets, preset);
                engine.applied_preset = Some(name.clone());
                events.changed = true;
                close = true;
            }
            if ui.button(t(lang, "preset_cancel")).clicked()
                || ui.input(|i| i.key_pressed(egui::Key::Escape))
            {
                close = true;
            }
        });
    });
    close |= modal.should_close();
    ctx.data_mut(|d| {
        if close {
            d.remove::<PresetSaveDraft>(id);
        } else {
            d.insert_temp(id, draft);
        }
    });
}

/// Rename or delete confirmation in progress in the preset manager.
#[derive(Debug, Clone)]
enum PresetEdit {
    Rename(usize, String),
    Delete(usize),
}

/// The preset manager of the Filters window: rename, delete (after confirmation) and
/// reorder. Renaming and deleting keep the streams' "last applied" name in step.
fn render_preset_manager(
    ui: &mut Ui,
    engines: &mut [TailEngine],
    presets: &mut Vec<FilterPreset>,
    events: &mut PresetEvents,
    theme: &CyberTheme,
    lang: Language,
) {
    ui.label(
        RichText::new(format!("⭐ {}", t(lang, "filter_presets")))
            .monospace()
            .strong()
            .color(theme.accent_color()),
    );
    if presets.is_empty() {
        ui.label(
            RichText::new(t(lang, "presets_none"))
                .monospace()
                .size(11.0)
                .color(theme.text_dim()),
        );
        return;
    }
    let edit_id = egui::Id::unique("preset_manager_edit");
    let mut edit = ui.data(|d| d.get_temp::<PresetEdit>(edit_id));
    let mut move_up = None;
    let mut move_down = None;
    let mut rename_done: Option<(usize, String)> = None;
    let mut delete_done: Option<usize> = None;
    let mut cancel = false;
    let count = presets.len();
    for (i, preset) in presets.iter().enumerate() {
        ui.horizontal(|ui| {
            if ui
                .add_enabled(i > 0, egui::Button::new("⬆"))
                .on_hover_text(t(lang, "move_up"))
                .on_disabled_hover_text(t(lang, "already_at_top"))
                .clicked()
            {
                move_up = Some(i);
            }
            if ui
                .add_enabled(i + 1 < count, egui::Button::new("⬇"))
                .on_hover_text(t(lang, "move_down"))
                .on_disabled_hover_text(t(lang, "already_at_bottom"))
                .clicked()
            {
                move_down = Some(i);
            }
            match &mut edit {
                Some(PresetEdit::Rename(idx, text)) if *idx == i => {
                    ui.add(egui::TextEdit::singleline(text).desired_width(160.0));
                    let name = text.trim().to_string();
                    let taken = crate::settings_model::preset_name_problem(presets, &name, Some(i))
                        == Some(crate::settings_model::PresetNameProblem::Taken);
                    if taken {
                        ui.label(
                            RichText::new(format!("⚠ {}", t(lang, "preset_name_taken")))
                                .monospace()
                                .size(11.0)
                                .color(theme.warn_color()),
                        );
                    }
                    let rename_disabled_tip = if name.is_empty() {
                        t(lang, "preset_name_required")
                    } else {
                        t(lang, "preset_name_taken")
                    };
                    if ui
                        .add_enabled(!name.is_empty() && !taken, egui::Button::new("✔"))
                        .on_hover_text(t(lang, "preset_rename"))
                        .on_disabled_hover_text(rename_disabled_tip)
                        .clicked()
                    {
                        rename_done = Some((i, name));
                    }
                    if ui
                        .button("✖")
                        .on_hover_text(t(lang, "preset_cancel"))
                        .clicked()
                    {
                        rename_done = Some((i, preset.name.clone()));
                    }
                }
                Some(PresetEdit::Delete(idx)) if *idx == i => {
                    ui.label(
                        RichText::new(
                            t(lang, "preset_delete_confirm").replace("{name}", &preset.name),
                        )
                        .monospace()
                        .color(theme.warn_color()),
                    );
                    if ui.button(t(lang, "preset_delete")).clicked() {
                        delete_done = Some(i);
                    }
                    if ui.button(t(lang, "preset_cancel")).clicked() {
                        cancel = true;
                    }
                }
                _ => {
                    ui.label(RichText::new(&preset.name).monospace().strong())
                        .on_hover_text(preset_summary(&preset.state, lang));
                    if ui
                        .small_button("✏")
                        .on_hover_text(t(lang, "preset_rename"))
                        .clicked()
                    {
                        edit = Some(PresetEdit::Rename(i, preset.name.clone()));
                    }
                    if ui
                        .small_button("🗑")
                        .on_hover_text(t(lang, "preset_delete"))
                        .clicked()
                    {
                        edit = Some(PresetEdit::Delete(i));
                    }
                }
            }
        });
    }
    if let Some((i, name)) = rename_done {
        let old = std::mem::replace(&mut presets[i].name, name.clone());
        if old != name {
            for eng in engines.iter_mut() {
                if eng
                    .applied_preset
                    .as_deref()
                    .is_some_and(|a| crate::filter_preset::same_name(a, &old))
                {
                    eng.applied_preset = Some(name.clone());
                }
            }
            events.changed = true;
        }
        edit = None;
    }
    if let Some(i) = delete_done {
        let removed = presets.remove(i);
        for eng in engines.iter_mut() {
            if eng
                .applied_preset
                .as_deref()
                .is_some_and(|a| crate::filter_preset::same_name(a, &removed.name))
            {
                eng.applied_preset = None;
            }
        }
        events.changed = true;
        edit = None;
    }
    if cancel {
        edit = None;
    }
    if let Some(i) = move_up {
        presets.swap(i, i - 1);
        edit = None;
        events.changed = true;
    }
    if let Some(i) = move_down {
        presets.swap(i, i + 1);
        edit = None;
        events.changed = true;
    }
    ui.data_mut(|d| {
        if let Some(e) = edit {
            d.insert_temp(edit_id, e);
        } else {
            d.remove::<PresetEdit>(edit_id);
        }
    });
}

/// The `ƒx` toggle of a stream's include side: term rows or one expression. `ƒx ⚠` in
/// the warning colour while the expression as typed does not compile.
fn expr_mode_toggle(ui: &mut Ui, engine: &mut TailEngine, theme: &CyberTheme, lang: Language) {
    let on = engine.filter_expr_mode();
    let broken = on && engine.expr_error().is_some();
    let (text, color) = match (on, broken) {
        (true, true) => ("ƒx ⚠", theme.warn_color()),
        (true, false) => ("ƒx", theme.accent_color()),
        _ => ("ƒx", theme.text_dim()),
    };
    let text = RichText::new(text).monospace().size(11.0).color(color);
    let text = if on { text.strong() } else { text };
    if ui
        .button(text)
        .on_hover_text(t(lang, "expr_toggle_tip"))
        .clicked()
    {
        engine.set_filter_expr_mode(!on);
    }
}

/// The expression field of a stream in expression mode: the text in the warning colour
/// while it does not compile, with the error and where it is under it (the last valid
/// expression filters meanwhile).
fn render_expr_field(
    ui: &mut Ui,
    engine: &mut TailEngine,
    theme: &CyberTheme,
    lang: Language,
    width: f32,
) {
    let mut text = engine.filter_expr().to_string();
    let error = engine.expr_error().cloned();
    let mut edit = egui::TextEdit::singleline(&mut text)
        .font(egui::TextStyle::Monospace)
        .hint_text("(payment OR refund) NOT retry")
        .desired_width(width);
    if error.is_some() {
        edit = edit.text_color(theme.warn_color().into());
    }
    let mut response = ui.add(edit);
    if let Some(e) = &error {
        response = response.on_hover_text(expr_error_text(lang, engine.filter_expr(), e));
    } else {
        response = response.on_hover_text(t(lang, "expr_toggle_tip"));
    }
    if response.changed() {
        engine.set_filter_expr(&text);
    }
    if !engine.filter_expr().is_empty()
        && ui
            .button("✖")
            .on_hover_text(t(lang, "clear_filter"))
            .clicked()
    {
        engine.set_filter_expr("");
    }
    if let Some(e) = &error {
        ui.label(
            RichText::new(format!(
                "⚠ {}",
                expr_error_text(lang, engine.filter_expr(), e)
            ))
            .monospace()
            .size(10.5)
            .color(theme.warn_color()),
        );
    }
}

/// `message at character N (detail)` for an expression error.
pub fn expr_error_text(lang: Language, text: &str, e: &crate::filter_expr::ExprError) -> String {
    crate::filter_expr::error_text(lang, text, e)
}

/// The term rows of one side of a stream: each row a field, its remove button and its
/// invalid-regex flag, then "add term" while fewer than `MAX_FILTER_TERMS`. In
/// expression mode the include side is the expression field.
fn render_term_rows(
    ui: &mut Ui,
    engine: &mut TailEngine,
    side: TermSide,
    theme: &CyberTheme,
    lang: Language,
) {
    if side == TermSide::Include {
        ui.horizontal(|ui| {
            expr_mode_toggle(ui, engine, theme, lang);
            if engine.filter_expr_mode() {
                ui.label(
                    RichText::new(format!("{}:", t(lang, "expr_heading")))
                        .monospace()
                        .color(theme.accent_color()),
                );
            }
        });
        if engine.filter_expr_mode() {
            ui.horizontal_wrapped(|ui| render_expr_field(ui, engine, theme, lang, 360.0));
            return;
        }
    }
    let (hint, color) = match side {
        TermSide::Include => ("ERROR|CRITICAL|Exception...", theme.accent_color()),
        TermSide::Exclude => ("healthcheck|ping|DEBUG...", theme.warn_color()),
    };
    ui.label(
        RichText::new(format!("{}:", t(lang, side.heading_key())))
            .monospace()
            .color(color),
    );
    let mut rows = side.terms(engine).to_vec();
    if rows.is_empty() {
        rows.push(String::new());
    }
    let mut changed = false;
    let mut remove = None;
    for (i, row) in rows.iter_mut().enumerate() {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format!("{}.", i + 1))
                    .monospace()
                    .color(theme.text_dim()),
            );
            changed |= ui
                .add(
                    egui::TextEdit::singleline(row)
                        .hint_text(hint)
                        .desired_width(260.0),
                )
                .changed();
            if ui
                .button("✖")
                .on_hover_text(t(lang, "filter_remove_term"))
                .clicked()
            {
                remove = Some(i);
            }
            if let Some(field) = side.field(engine, i) {
                field_term_badge(ui, theme, lang, field);
            }
            if side.invalid(engine, i) {
                ui.label(
                    RichText::new(format!("⚠ {}", t(lang, "filter_term_invalid")))
                        .monospace()
                        .size(11.0)
                        .color(theme.warn_color()),
                );
            }
        });
    }
    if let Some(i) = remove {
        rows.remove(i);
        changed = true;
    }
    if rows.len() < MAX_FILTER_TERMS
        && ui
            .small_button(format!("+ {}", t(lang, "filter_add_term")))
            .clicked()
    {
        rows.push(String::new());
        changed = true;
    }
    if changed {
        side.set(engine, rows);
    }
}

/// The Filters window: the preset manager, then every stream with its include and
/// exclude term rows and its case and regex toggles. `focus` names the stream a `+`
/// button or "Manage presets" asked for: it is opened and scrolled to once.
pub fn render_filters_content(
    ui: &mut Ui,
    engines: &mut [TailEngine],
    presets: &mut Vec<FilterPreset>,
    events: &mut PresetEvents,
    focus: Option<&mut Option<PathBuf>>,
    theme: &CyberTheme,
    lang: Language,
) {
    let active_streams = engines.iter().filter(|e| e.is_filter_active()).count();

    ui.horizontal(|ui| {
        ui.heading(
            RichText::new(format!("🔍 {}", t(lang, "filters")))
                .monospace()
                .color(theme.accent_color()),
        );
        if active_streams > 0 {
            ui.label(
                RichText::new(format!("({} {})", active_streams, t(lang, "active_count")))
                    .monospace()
                    .color(theme.accent_color())
                    .strong(),
            );
        }
    });

    ui.label(
        RichText::new(t(lang, "filter_terms_desc"))
            .monospace()
            .size(11.0)
            .color(theme.text_dim()),
    );

    // The global filter applies on top of every stream listed below.
    if let Some(global) = engines.first().and_then(|e| e.global_filter()) {
        ui.add_space(6.0);
        ui.label(
            RichText::new(format!(
                "🌐 {}\n{}",
                t(lang, "global_filter_badge_tip"),
                global_terms_text(global)
            ))
            .monospace()
            .size(11.0)
            .color(theme.accent_color()),
        );
    }
    ui.add_space(6.0);
    render_preset_manager(ui, engines, presets, events, theme, lang);
    ui.add_space(8.0);

    let focus_path = focus.as_deref().cloned().flatten();
    for engine in engines.iter_mut() {
        let file_name = match engine.source_title() {
            Some(title) => title,
            None => if engine.is_stdin() {
                Some(crate::stdin_source::STDIN_TITLE)
            } else {
                engine.path.file_name().and_then(|n| n.to_str())
            }
            .unwrap_or("Log")
            .to_string(),
        };
        let is_focus = focus_path
            .as_deref()
            .is_some_and(|p| paths_equal_fast(p, &engine.path));
        let header = egui::CollapsingHeader::new(
            RichText::new(format!("📄 {}", file_name))
                .monospace()
                .strong(),
        )
        .id_salt(egui::Id::unique("filters_stream").with(&engine.path))
        .default_open(engines_default_open(engine))
        .open(is_focus.then_some(true));
        let resp = header.show(ui, |ui| {
            render_term_rows(ui, engine, TermSide::Include, theme, lang);
            ui.add_space(4.0);
            render_term_rows(ui, engine, TermSide::Exclude, theme, lang);
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                // Match Case toggle
                let case_text = if engine.filter_case_sensitive {
                    RichText::new("Aa").strong().color(theme.accent_color())
                } else {
                    RichText::new("Aa").color(theme.text_dim())
                };
                if ui
                    .button(case_text)
                    .on_hover_text(t(lang, "case_sensitive_tip"))
                    .clicked()
                {
                    engine.filter_case_sensitive = !engine.filter_case_sensitive;
                    engine.refresh_filters();
                }

                // Regex toggle
                let regex_text = if engine.filter_is_regex {
                    RichText::new(".*").strong().color(theme.accent_color())
                } else {
                    RichText::new(".*").color(theme.text_dim())
                };
                if ui
                    .button(regex_text)
                    .on_hover_text(t(lang, "tip_regex_checkbox"))
                    .clicked()
                {
                    engine.filter_is_regex = !engine.filter_is_regex;
                    engine.refresh_filters();
                }
            });
        });
        if is_focus {
            resp.header_response.scroll_to_me(Some(egui::Align::TOP));
        }
        ui.add_space(4.0);
    }
    // Consumed once drawn, and also when its stream was closed meanwhile, so a later
    // reopening of that file does not scroll the window to it.
    if let Some(f) = focus {
        *f = None;
    }
}

/// A stream starts open in the Filters window when it has more than one term.
fn engines_default_open(engine: &TailEngine) -> bool {
    engine.extra_include_terms() > 0 || engine.extra_exclude_terms() > 0
}

pub fn render_highlights_content(
    ui: &mut Ui,
    global_rules: &mut Vec<HighlightRule>,
    engines: &mut [TailEngine],
    theme: &CyberTheme,
    lang: Language,
) {
    let total_rules = global_rules.len();
    let active_rules = global_rules
        .iter()
        .filter(|r| r.enabled && !r.pattern.is_empty())
        .count();

    ui.horizontal(|ui| {
        ui.heading(
            RichText::new(format!("⚡ {}", t(lang, "highlight_rules")))
                .monospace()
                .color(theme.warn_color()),
        );
        ui.label(
            RichText::new(format!(
                "({}/{} {})",
                active_rules,
                total_rules,
                t(lang, "active_count")
            ))
            .monospace()
            .color(theme.accent_color())
            .strong(),
        );
    });

    ui.label(
        RichText::new(t(lang, "color_filters_desc"))
            .monospace()
            .size(11.0)
            .color(theme.text_dim()),
    );

    ui.label(
        RichText::new(t(lang, "rules_order_hint"))
            .monospace()
            .size(11.0)
            .color(theme.secondary_accent()),
    );

    ui.add_space(8.0);

    let mut rules_changed = false;
    let mut to_remove = None;
    let mut to_move_up = None;
    let mut to_move_down = None;

    ScrollArea::vertical().show(ui, |ui| {
        let rules_len = global_rules.len();
        for (i, rule) in global_rules.iter_mut().enumerate() {
            ui.group(|ui| {
                ui.horizontal(|ui| {
                    if ui.checkbox(&mut rule.enabled, "").changed() {
                        rules_changed = true;
                    }

                    // Move Up / Move Down buttons for priority reordering (disabled when at boundary)
                    let up_btn = ui
                        .add_enabled(i > 0, egui::Button::new("⬆"))
                        .on_hover_text(t(lang, "move_up"))
                        .on_disabled_hover_text(t(lang, "already_at_top"));
                    if up_btn.clicked() {
                        to_move_up = Some(i);
                    }
                    let down_btn = ui
                        .add_enabled(i + 1 < rules_len, egui::Button::new("⬇"))
                        .on_hover_text(t(lang, "move_down"))
                        .on_disabled_hover_text(t(lang, "already_at_bottom"));
                    if down_btn.clicked() {
                        to_move_down = Some(i);
                    }

                    ui.label(RichText::new(format!("#{}:", i + 1)).monospace());
                    if ui
                        .add(
                            egui::TextEdit::singleline(&mut rule.pattern)
                                .hint_text(t(lang, "hint_rule_pattern")),
                        )
                        .changed()
                    {
                        rules_changed = true;
                    }
                    if ui
                        .checkbox(&mut rule.is_regex, "Regex")
                        .on_hover_text(t(lang, "tip_regex_checkbox"))
                        .changed()
                    {
                        rules_changed = true;
                    }
                    if rule.is_regex
                        && ui
                            .checkbox(&mut rule.captures_only, t(lang, "captures_only"))
                            .on_hover_text(t(lang, "tip_captures_only"))
                            .changed()
                    {
                        rules_changed = true;
                    }

                    // Match case toggle for highlight rule
                    let case_text = if rule.case_sensitive {
                        RichText::new("Aa").strong().color(theme.accent_color())
                    } else {
                        RichText::new("Aa").color(theme.text_dim())
                    };
                    if ui
                        .button(case_text)
                        .on_hover_text(t(lang, "case_sensitive_tip"))
                        .clicked()
                    {
                        rule.case_sensitive = !rule.case_sensitive;
                        rules_changed = true;
                    }

                    // Bold and Italic toggles
                    if ui
                        .checkbox(&mut rule.bold, "B")
                        .on_hover_text(t(lang, "bold"))
                        .changed()
                    {
                        rules_changed = true;
                    }
                    if ui
                        .checkbox(&mut rule.italic, "I")
                        .on_hover_text(t(lang, "italic"))
                        .changed()
                    {
                        rules_changed = true;
                    }

                    // Sound Alert Preset Selector & Test Button
                    let mut curr_alert = rule.sound_alert;
                    egui::ComboBox::from_id_salt(format!("sound_alert_{}", i))
                        .selected_text(RichText::new(curr_alert.name()).monospace().size(11.0))
                        .width(75.0)
                        .show_ui(ui, |ui| {
                            for alert in crate::audio::SoundAlertPreset::all() {
                                if ui
                                    .selectable_value(&mut curr_alert, *alert, alert.name())
                                    .clicked()
                                {
                                    rule.sound_alert = *alert;
                                    rules_changed = true;
                                }
                            }
                        });

                    if rule.sound_alert != crate::audio::SoundAlertPreset::None
                        && ui
                            .button("▶")
                            .on_hover_text(t(lang, "sound_test_tip"))
                            .clicked()
                    {
                        rule.sound_alert.play();
                    }

                    if ui
                        .checkbox(&mut rule.auto_bookmark, t(lang, "rule_auto_bookmark"))
                        .on_hover_text(t(lang, "rule_auto_bookmark_tip"))
                        .changed()
                    {
                        rules_changed = true;
                    }
                    let notify_off = crate::notifications::unavailable();
                    if ui
                        .add_enabled(
                            notify_off.is_none(),
                            egui::Checkbox::new(&mut rule.notify, t(lang, "rule_notify")),
                        )
                        .on_hover_text(t(lang, "rule_notify_tip"))
                        .on_disabled_hover_text(t(lang, notify_off.unwrap_or_default()))
                        .changed()
                    {
                        rules_changed = true;
                    }

                    ui.label(RichText::new("FG:").monospace().size(11.0));
                    if ui.color_edit_button_srgb(&mut rule.fg_color).changed() {
                        rules_changed = true;
                    }

                    ui.label(RichText::new("BG:").monospace().size(11.0));
                    if ui.color_edit_button_srgb(&mut rule.bg_color).changed() {
                        rules_changed = true;
                    }

                    // Sample preview
                    let fg =
                        Color32::from_rgb(rule.fg_color[0], rule.fg_color[1], rule.fg_color[2]);
                    let bg =
                        Color32::from_rgb(rule.bg_color[0], rule.bg_color[1], rule.bg_color[2]);
                    let mut preview = RichText::new(format!(" {} ", t(lang, "preview")))
                        .color(fg)
                        .background_color(bg)
                        .monospace();
                    if rule.bold {
                        preview = preview.strong();
                    }
                    if rule.italic {
                        preview = preview.italics();
                    }
                    ui.label(preview);

                    if ui
                        .button("🗑")
                        .on_hover_text(t(lang, "delete_rule"))
                        .clicked()
                    {
                        to_remove = Some(i);
                        rules_changed = true;
                    }
                });
            });
        }
    });

    if let Some(i) = to_move_up {
        global_rules.swap(i, i - 1);
        rules_changed = true;
    }
    if let Some(i) = to_move_down {
        global_rules.swap(i, i + 1);
        rules_changed = true;
    }
    if let Some(idx) = to_remove {
        global_rules.remove(idx);
    }

    if ui
        .button(RichText::new(t(lang, "add_rule")).monospace())
        .on_hover_text(t(lang, "tip_add_rule"))
        .clicked()
    {
        global_rules.push(HighlightRule::new(
            "",
            [255, 255, 255],
            [0, 100, 200],
            false,
        ));
        rules_changed = true;
    }

    if render_rule_set_controls(ui, global_rules, theme, lang) {
        rules_changed = true;
    }

    if rules_changed {
        for engine in engines {
            engine.set_highlight_rules(global_rules.clone());
        }
    }
}

/// A rule set read from a file, waiting in the Highlights dialog for Append or Replace
/// (`confirm` once Replace asked for its confirmation).
#[derive(Debug, Clone, Default)]
struct RuleImport {
    file: String,
    rules: Vec<HighlightRule>,
    confirm: bool,
}

/// Outcome of the last rule set export or import, shown under its buttons (text, error).
type RuleSetNotice = (String, bool);

/// The text of a refused rule set import.
fn rule_set_error_text(lang: Language, file: &str, err: &crate::config::RuleSetError) -> String {
    use crate::config::RuleSetError;
    match err {
        RuleSetError::NotARuleSet => t(lang, "rules_not_a_set").replace("{file}", file),
        RuleSetError::NewerVersion(v) => t(lang, "rules_newer_version")
            .replace("{file}", file)
            .replace("{version}", &v.to_string()),
        RuleSetError::Io(error) => t(lang, "rules_read_failed")
            .replace("{file}", file)
            .replace("{error}", error),
    }
}

/// "Export rules…" and "Import rules…" of the Highlights dialog: the export writes every
/// rule to a `*.fasttail-rules.ini` file; the import previews the file's rules, then
/// appends them (skipping duplicates) or replaces every rule after a confirmation.
/// Returns `true` when the rules changed.
fn render_rule_set_controls(
    ui: &mut Ui,
    rules: &mut Vec<HighlightRule>,
    theme: &CyberTheme,
    lang: Language,
) -> bool {
    let import_id = egui::Id::unique("rule_set_import");
    let notice_id = egui::Id::unique("rule_set_notice");
    // Moved out of temp memory and put back at the end: no copy of the rules per frame.
    let mut import: Option<RuleImport> = ui.data_mut(|d| d.remove_temp(import_id));
    let mut notice: Option<RuleSetNotice> = ui.data_mut(|d| d.remove_temp(notice_id));
    let mut changed = false;

    ui.horizontal(|ui| {
        if ui
            .add_enabled(
                !rules.is_empty(),
                egui::Button::new(
                    RichText::new(format!("⬇ {}", t(lang, "rules_export"))).monospace(),
                ),
            )
            .on_hover_text(t(lang, "rules_export_tip"))
            .on_disabled_hover_text(t(lang, "rules_export_empty"))
            .clicked()
        {
            if let Some(target) = rfd::FileDialog::new()
                .set_title(t(lang, "rules_export"))
                .set_file_name(format!("highlights{}", crate::config::RULE_SET_SUFFIX))
                .add_filter("FastTail rules (*.ini)", &["ini"])
                .save_file()
            {
                let file = target.display().to_string();
                notice = Some(match crate::config::write_rule_set(&target, rules) {
                    Ok(()) => (
                        t(lang, "rules_exported")
                            .replace("{n}", &rules.len().to_string())
                            .replace("{file}", &file),
                        false,
                    ),
                    Err(err) => (
                        format!("{} ({file}): {err}", t(lang, "export_failed")),
                        true,
                    ),
                });
            }
        }
        if ui
            .button(RichText::new(format!("⬆ {}", t(lang, "rules_import"))).monospace())
            .on_hover_text(t(lang, "rules_import_tip"))
            .clicked()
        {
            if let Some(source) = rfd::FileDialog::new()
                .set_title(t(lang, "rules_import"))
                .add_filter("FastTail rules (*.ini)", &["ini"])
                .add_filter("Notepad++ (*.xml)", &["xml"])
                .pick_file()
            {
                let file = source
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| source.display().to_string());
                match crate::config::read_rule_set(&source) {
                    Ok(incoming) => {
                        import = Some(RuleImport {
                            file,
                            rules: incoming,
                            confirm: false,
                        });
                        notice = None;
                    }
                    Err(err) => {
                        import = None;
                        notice = Some((rule_set_error_text(lang, &file, &err), true));
                    }
                }
            }
        }
    });

    if let Some(pending) = import.as_mut() {
        let mut close = false;
        ui.group(|ui| {
            ui.label(
                RichText::new(
                    t(lang, "rules_import_preview")
                        .replace("{file}", &pending.file)
                        .replace("{n}", &pending.rules.len().to_string()),
                )
                .monospace()
                .color(theme.accent_color()),
            );
            const PREVIEW: usize = 5;
            for rule in pending.rules.iter().take(PREVIEW) {
                let fg = Color32::from_rgb(rule.fg_color[0], rule.fg_color[1], rule.fg_color[2]);
                let bg = Color32::from_rgb(rule.bg_color[0], rule.bg_color[1], rule.bg_color[2]);
                ui.label(
                    RichText::new(format!(" {} ", rule.pattern))
                        .monospace()
                        .size(11.0)
                        .color(fg)
                        .background_color(bg),
                );
            }
            if pending.rules.len() > PREVIEW {
                ui.label(RichText::new("…").monospace().color(theme.text_dim()));
            }
            let any = !pending.rules.is_empty();
            ui.horizontal(|ui| {
                if pending.confirm {
                    ui.label(
                        RichText::new(
                            t(lang, "rules_replace_confirm")
                                .replace("{n}", &rules.len().to_string()),
                        )
                        .monospace()
                        .color(theme.warn_color()),
                    );
                    if ui
                        .button(RichText::new(t(lang, "rules_import_replace")).monospace())
                        .clicked()
                    {
                        *rules = std::mem::take(&mut pending.rules);
                        notice = Some((
                            t(lang, "rules_replaced").replace("{n}", &rules.len().to_string()),
                            false,
                        ));
                        changed = true;
                        close = true;
                    }
                } else {
                    if ui
                        .add_enabled(
                            any,
                            egui::Button::new(
                                RichText::new(t(lang, "rules_import_append")).monospace(),
                            ),
                        )
                        .on_hover_text(t(lang, "rules_import_append_tip"))
                        .on_disabled_hover_text(t(lang, "rules_import_append_tip"))
                        .clicked()
                    {
                        let incoming = std::mem::take(&mut pending.rules);
                        let total = incoming.len();
                        let skipped = crate::config::append_rules(rules, incoming);
                        notice = Some((
                            t(lang, "rules_appended")
                                .replace("{added}", &(total - skipped).to_string())
                                .replace("{skipped}", &skipped.to_string()),
                            false,
                        ));
                        changed = total > skipped;
                        close = true;
                    }
                    if ui
                        .add_enabled(
                            any,
                            egui::Button::new(
                                RichText::new(t(lang, "rules_import_replace")).monospace(),
                            ),
                        )
                        .on_hover_text(t(lang, "rules_import_replace_tip"))
                        .on_disabled_hover_text(t(lang, "rules_import_replace_tip"))
                        .clicked()
                    {
                        pending.confirm = true;
                    }
                }
                if ui
                    .button(RichText::new(t(lang, "rules_import_cancel")).monospace())
                    .clicked()
                {
                    close = true;
                }
            });
        });
        if close {
            import = None;
        }
    }

    if let Some((text, error)) = &notice {
        ui.label(RichText::new(text).monospace().size(11.0).color(if *error {
            theme.warn_color()
        } else {
            theme.accent_color()
        }));
    }

    ui.data_mut(|d| {
        d.remove::<RuleImport>(import_id);
        d.remove::<RuleSetNotice>(notice_id);
        if let Some(pending) = import {
            d.insert_temp(import_id, pending);
        }
        if let Some(n) = notice {
            d.insert_temp(notice_id, n);
        }
    });
    changed
}

#[allow(clippy::too_many_arguments)]
/// PIN lock section of the settings: the master switch (lock when the screensaver ends),
/// the PIN editor and a "lock now" button. The typed PIN never leaves this function in
/// clear — only its scrambled form is stored (see `crate::config::scramble_pin`).
fn render_lock_settings(
    ui: &mut Ui,
    lang: Language,
    lock_enabled: &mut bool,
    lock_pin: &mut String,
    lock_now: &mut bool,
) {
    ui.label(
        RichText::new(format!("🔒 {}", t(lang, "lock_section")))
            .monospace()
            .strong(),
    );
    ui.checkbox(lock_enabled, t(lang, "lock_enable"));

    let draft_id = ui.scope_id().with("lock_pin_draft");
    let mut draft: String = ui.data_mut(|d| d.get_temp(draft_id).unwrap_or_default());
    ui.horizontal(|ui| {
        ui.label(RichText::new(format!("{}:", t(lang, "lock_pin"))).monospace());
        let field = ui.add(
            egui::TextEdit::singleline(&mut draft)
                .password(true)
                .desired_width(90.0)
                .hint_text(t(lang, "lock_pin_hint")),
        );
        let valid = crate::config::is_valid_pin(&draft);
        // Enter confirms the PIN, like the button next to it.
        let entered = valid && field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        if entered
            || ui
                .add_enabled(valid, egui::Button::new(t(lang, "lock_save_pin")))
                .on_disabled_hover_text(t(lang, "lock_pin_hint"))
                .clicked()
        {
            *lock_pin = crate::config::scramble_pin(draft.trim());
            draft.clear();
        }
        if ui
            .add_enabled(
                !lock_pin.is_empty(),
                egui::Button::new(t(lang, "lock_clear_pin")),
            )
            .on_disabled_hover_text(t(lang, "lock_needs_pin"))
            .clicked()
        {
            lock_pin.clear();
            *lock_enabled = false;
            draft.clear();
        }
    });
    ui.data_mut(|d| d.insert_temp(draft_id, draft));

    if ui
        .add_enabled(!lock_pin.is_empty(), egui::Button::new(t(lang, "lock_now")))
        .on_hover_text(t(lang, "lock_now_tip"))
        .on_disabled_hover_text(t(lang, "lock_needs_pin"))
        .clicked()
    {
        *lock_now = true;
    }
    ui.label(RichText::new(t(lang, "lock_note")).small());
}

#[allow(clippy::too_many_arguments)]
pub fn render_settings_content(
    ui: &mut Ui,
    theme: &mut CyberTheme,
    lang: &mut Language,
    screensaver_enabled: &mut bool,
    screensaver_timeout_mins: &mut u32,
    test_screensaver: &mut bool,
    telemetry_enabled: &mut bool,
    sound_enabled: &mut bool,
    borderless: &mut bool,
    show_line_numbers: &mut bool,
    font_size: &mut f32,
    level_colors: &mut bool,
    auto_highlight: &mut bool,
    auto_kinds: &mut TokenKinds,
    external_tools: &mut Vec<ExternalTool>,
    rules: &[HighlightRule],
    tool_runner: &mut ToolRunner,
    language_auto: &mut bool,
    lock_enabled: &mut bool,
    lock_pin: &mut String,
    lock_now: &mut bool,
    overview_strip: &mut bool,
    time_delta: &mut TimeDeltaPrefs,
) {
    ui.heading(RichText::new(format!("⚙ {}", t(*lang, "settings").to_uppercase())).monospace());
    ui.add_space(10.0);

    // Theme selector
    ui.horizontal(|ui| {
        ui.label(RichText::new(format!("{}:", t(*lang, "theme"))).monospace());
        ui.selectable_value(theme, CyberTheme::Tron, "Tron")
            .clicked();
        ui.selectable_value(theme, CyberTheme::Matrix, "Matrix")
            .clicked();
        ui.selectable_value(theme, CyberTheme::Blade, "Blade")
            .clicked();
        ui.selectable_value(theme, CyberTheme::Light, t(*lang, "theme_light"))
            .clicked();
        ui.selectable_value(theme, CyberTheme::Commander, "Commander")
            .clicked();
    });

    ui.add_space(6.0);

    // Language selector: a combo box, so the row stays one line however many languages
    // ship with the build. The first entry follows the operating system, which is what a
    // fresh install does until a language is picked here.
    ui.horizontal(|ui| {
        ui.label(RichText::new(format!("{}:", t(*lang, "language"))).monospace());
        let detected = Language::detect();
        let system_label = format!("{} ({})", t(*lang, "language_system"), detected.name());
        let selected = if *language_auto {
            system_label.clone()
        } else {
            lang.name().to_owned()
        };
        egui::ComboBox::from_id_salt("language_select")
            .selected_text(RichText::new(selected).monospace())
            .width(220.0)
            .show_ui(ui, |ui| {
                if ui
                    .selectable_label(*language_auto, &system_label)
                    .on_hover_text(t(*lang, "language_system_tip"))
                    .clicked()
                {
                    *language_auto = true;
                    *lang = detected;
                }
                ui.separator();
                for choice in Language::ALL {
                    let picked = !*language_auto && *lang == *choice;
                    if ui.selectable_label(picked, choice.name()).clicked() {
                        *language_auto = false;
                        *lang = *choice;
                    }
                }
            });
    });

    ui.add_space(6.0);

    // Interface zoom: the same value `Ctrl +`, `Ctrl -`, `Ctrl 0` and `Ctrl + wheel`
    // move, so the buttons here and the shortcuts can never disagree.
    ui.horizontal(|ui| {
        ui.label(RichText::new(format!("{}:", t(*lang, "zoom"))).monospace());
        let zoom = ui.ctx().zoom_factor();
        if ui
            .button(" - ")
            .on_hover_text(t(*lang, "zoom_tip"))
            .clicked()
        {
            ui.ctx()
                .set_zoom_factor(crate::config::stepped_zoom(zoom, -1));
        }
        ui.label(
            RichText::new(format!("🔍 {}%", crate::config::zoom_percent(zoom)))
                .monospace()
                .strong(),
        )
        .on_hover_text(t(*lang, "zoom_tip"));
        if ui
            .button(" + ")
            .on_hover_text(t(*lang, "zoom_tip"))
            .clicked()
        {
            ui.ctx()
                .set_zoom_factor(crate::config::stepped_zoom(zoom, 1));
        }
        if ui
            .button("100%")
            .on_hover_text(t(*lang, "zoom_tip"))
            .clicked()
        {
            ui.ctx().set_zoom_factor(1.0);
        }
    });

    ui.add_space(6.0);

    // Log font size in points: independent of the zoom, which scales the whole UI.
    ui.horizontal(|ui| {
        ui.label(RichText::new(format!("{}:", t(*lang, "font_size"))).monospace());
        if ui
            .button(" - ")
            .on_hover_text(t(*lang, "font_dec_tip"))
            .clicked()
        {
            *font_size = (*font_size - 1.0).max(crate::config::MIN_FONT_SIZE);
        }
        ui.label(
            RichText::new(format!("{:.0} pt", *font_size))
                .monospace()
                .strong(),
        );
        if ui
            .button(" + ")
            .on_hover_text(t(*lang, "font_inc_tip"))
            .clicked()
        {
            *font_size = (*font_size + 1.0).min(crate::config::MAX_FONT_SIZE);
        }
        if ui
            .button("100%")
            .on_hover_text(t(*lang, "font_reset_tip"))
            .clicked()
        {
            *font_size = crate::config::DEFAULT_FONT_SIZE;
        }
    });

    ui.add_space(6.0);
    ui.separator();
    ui.add_space(6.0);

    // Screensaver controls
    ui.checkbox(screensaver_enabled, t(*lang, "screensaver"));
    if *screensaver_enabled {
        ui.horizontal(|ui| {
            ui.label(t(*lang, "screensaver_timeout"));
            ui.add(
                egui::DragValue::new(screensaver_timeout_mins)
                    .range(crate::settings_model::SCREENSAVER_TIMEOUT_MINS),
            )
            .on_hover_text(t(*lang, "screensaver_zero_off"));
            ui.add_space(8.0);
            if ui.button(t(*lang, "test_screensaver")).clicked() {
                *test_screensaver = true;
            }
        });
    }

    ui.add_space(6.0);
    render_lock_settings(ui, *lang, lock_enabled, lock_pin, lock_now);

    ui.add_space(6.0);
    ui.checkbox(telemetry_enabled, t(*lang, "telemetry"));
    ui.checkbox(sound_enabled, t(*lang, "sound_fx"));
    ui.checkbox(borderless, t(*lang, "borderless"));
    ui.checkbox(show_line_numbers, t(*lang, "default_line_numbers"))
        .on_hover_text(t(*lang, "default_columns_tip"));
    ui.checkbox(level_colors, t(*lang, "level_colors"))
        .on_hover_text(t(*lang, "level_colors_tip"));
    ui.checkbox(auto_highlight, t(*lang, "auto_highlight"))
        .on_hover_text(t(*lang, "auto_highlight_tip"));
    if *auto_highlight {
        ui.horizontal_wrapped(|ui| {
            ui.add_space(18.0);
            for kind in TokenKind::ALL {
                let mut on = auto_kinds.contains(kind);
                let label = RichText::new(t(*lang, kind.name_key()))
                    .monospace()
                    .color(theme.token_color(kind));
                if ui.checkbox(&mut on, label).changed() {
                    auto_kinds.set(kind, on);
                }
            }
        });
    }
    ui.checkbox(overview_strip, t(*lang, "overview_strip"))
        .on_hover_text(t(*lang, "overview_strip_tip"));
    ui.checkbox(&mut time_delta.show, t(*lang, "default_time_delta"))
        .on_hover_text(t(*lang, "default_columns_tip"));
    ui.horizontal(|ui| {
        ui.label(t(*lang, "time_delta_gap"));
        ui.add(
            egui::DragValue::new(&mut time_delta.gap_ms)
                .range(crate::settings_model::TIME_DELTA_GAP_MS)
                .speed(10.0)
                .suffix(" ms"),
        );
    });

    ui.add_space(6.0);
    ui.separator();
    ui.add_space(6.0);
    render_external_tools_editor(ui, *lang, external_tools, rules, tool_runner);
}

/// Settings section listing the external tools: one editable card per tool with name,
/// program, arguments, shortcut, bound rule, `{match}` regex, shell flag and the count of
/// dropped rule-bound runs.
fn render_external_tools_editor(
    ui: &mut Ui,
    lang: Language,
    external_tools: &mut Vec<ExternalTool>,
    rules: &[HighlightRule],
    tool_runner: &mut ToolRunner,
) {
    let (dim, warn) = (ui.visuals().weak_text_color(), ui.visuals().warn_fg_color);
    ui.label(
        RichText::new(format!("🛠 {}", t(lang, "ext_tools")))
            .monospace()
            .strong(),
    );
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(format!(
                "{}: {}",
                t(lang, "ext_tools_placeholders"),
                crate::external_tools::PLACEHOLDERS.join(" ")
            ))
            .monospace()
            .small()
            .color(dim),
        );
        // The fields alone do not say what a tool is *for*: point at the recipes.
        ui.hyperlink_to(
            RichText::new(t(lang, "ext_tools_cookbook")).small(),
            "https://github.com/matteobaccan/FastTail/blob/main/docs/external-tools-cookbook.md",
        )
        .on_hover_text(t(lang, "ext_tools_cookbook_tip"));
    });
    ui.add_space(4.0);

    let mut remove: Option<usize> = None;
    let mut rule_patterns: Vec<&str> = rules.iter().map(|r| r.pattern.as_str()).collect();
    rule_patterns.dedup();
    for (i, tool) in external_tools.iter_mut().enumerate() {
        ui.group(|ui| {
            egui::Grid::new(("ext_tool", i))
                .num_columns(2)
                .spacing([8.0, 4.0])
                .show(ui, |ui| {
                    ui.label(RichText::new(t(lang, "ext_tool_name")).monospace());
                    ui.add(egui::TextEdit::singleline(&mut tool.name).desired_width(260.0));
                    ui.end_row();

                    ui.label(RichText::new(t(lang, "ext_tool_program")).monospace());
                    ui.add(
                        egui::TextEdit::singleline(&mut tool.program)
                            .desired_width(260.0)
                            .hint_text("code"),
                    );
                    ui.end_row();

                    ui.label(RichText::new(t(lang, "ext_tool_args")).monospace());
                    ui.add(
                        egui::TextEdit::singleline(&mut tool.args)
                            .desired_width(260.0)
                            .hint_text("-g \"{file}:{lineno}\""),
                    );
                    ui.end_row();

                    ui.label(RichText::new(t(lang, "ext_tool_shortcut")).monospace());
                    ui.horizontal(|ui| {
                        let mut text = tool.shortcut.clone().unwrap_or_default();
                        if ui
                            .add(
                                egui::TextEdit::singleline(&mut text)
                                    .desired_width(140.0)
                                    .hint_text("Ctrl+Shift+F9"),
                            )
                            .changed()
                        {
                            let trimmed = text.trim().to_string();
                            tool.shortcut = (!trimmed.is_empty()).then_some(trimmed);
                        }
                        if crate::settings_model::tool_problems(tool, &[])
                            .contains(&crate::settings_model::ToolProblem::BadShortcut)
                        {
                            ui.label(
                                RichText::new(t(lang, "ext_tool_bad_shortcut"))
                                    .small()
                                    .color(warn),
                            );
                        }
                        // A built-in shortcut on the same key wins: the tool does not fire.
                        if let Some(id) = tool
                            .parsed_shortcut()
                            .and_then(crate::ui::keys::built_in_holder)
                        {
                            ui.label(
                                RichText::new(
                                    t(lang, "keys_tool_conflict")
                                        .replace("{0}", t(lang, crate::actions::get(id).name)),
                                )
                                .small()
                                .color(warn),
                            );
                        }
                    });
                    ui.end_row();

                    ui.label(RichText::new(t(lang, "ext_tool_rule")).monospace());
                    ui.horizontal(|ui| {
                        let none = t(lang, "ext_tool_no_rule");
                        let selected = tool.bound_rule.clone().unwrap_or_else(|| none.to_string());
                        egui::ComboBox::from_id_salt(("ext_tool_rule", i))
                            .width(180.0)
                            .selected_text(RichText::new(&selected).monospace())
                            .show_ui(ui, |ui| {
                                if ui
                                    .selectable_label(tool.bound_rule.is_none(), none)
                                    .clicked()
                                {
                                    tool.bound_rule = None;
                                }
                                for pat in &rule_patterns {
                                    let is_sel = tool.bound_rule.as_deref() == Some(*pat);
                                    if ui
                                        .selectable_label(is_sel, RichText::new(*pat).monospace())
                                        .clicked()
                                    {
                                        tool.bound_rule = Some((*pat).to_string());
                                    }
                                }
                            });
                        if crate::settings_model::tool_problems(tool, &rule_patterns)
                            .contains(&crate::settings_model::ToolProblem::MissingRule)
                        {
                            ui.label(
                                RichText::new(t(lang, "ext_tool_rule_missing"))
                                    .small()
                                    .color(warn),
                            );
                        }
                    });
                    ui.end_row();

                    ui.label(RichText::new(t(lang, "ext_tool_match")).monospace());
                    {
                        let mut text = tool.match_pattern.clone().unwrap_or_default();
                        if ui
                            .add(
                                egui::TextEdit::singleline(&mut text)
                                    .desired_width(260.0)
                                    .hint_text("req=([0-9]+)"),
                            )
                            .changed()
                        {
                            tool.match_pattern = (!text.is_empty()).then_some(text);
                        }
                    }
                    ui.end_row();
                });
            ui.horizontal(|ui| {
                ui.checkbox(&mut tool.use_shell, t(lang, "ext_tool_shell"));
                if tool.use_shell {
                    ui.label(
                        RichText::new(format!("⚠ {}", t(lang, "ext_tool_shell_warn")))
                            .small()
                            .color(warn),
                    );
                }
            });
            ui.horizontal(|ui| {
                if tool.bound_rule.is_some() {
                    ui.label(
                        RichText::new(format!(
                            "{}: {}",
                            t(lang, "ext_tool_dropped"),
                            tool_runner.dropped_for(&tool.name)
                        ))
                        .monospace()
                        .small()
                        .color(dim),
                    );
                }
                if ui
                    .button(RichText::new(format!("🗑 {}", t(lang, "ext_tool_remove"))).small())
                    .clicked()
                {
                    remove = Some(i);
                }
            });
        });
        ui.add_space(4.0);
    }
    if let Some(i) = remove {
        external_tools.remove(i);
    }
    if ui
        .button(RichText::new(format!("➕ {}", t(lang, "ext_tool_add"))).monospace())
        .clicked()
    {
        let n = external_tools.len() + 1;
        external_tools.push(ExternalTool::new(
            &format!("{} {n}", t(lang, "ext_tool_default_name")),
            "",
            "{line}",
        ));
    }
    if let Some(err) = tool_runner.last_error.as_deref() {
        ui.label(
            RichText::new(format!("{}: {err}", t(lang, "ext_tool_run_failed")))
                .small()
                .color(warn),
        );
    }
}

fn render_markdown_stream(
    ui: &mut Ui,
    engine: &mut TailEngine,
    theme: &CyberTheme,
    lang: Language,
    markdown_caches: &mut MarkdownCaches,
) {
    if engine.total_lines() == 0 {
        ui.centered_and_justified(|ui| {
            ui.label(
                RichText::new(t(lang, "file_empty"))
                    .monospace()
                    .color(theme.text_dim()),
            );
        });
        return;
    }

    engine.ensure_markdown_text();
    let text: &str = engine
        .markdown_text_cache
        .as_ref()
        .map(|(_, s)| s.as_str())
        .unwrap_or("");

    let mut scroll_area = ScrollArea::both()
        .auto_shrink([false, false])
        .stick_to_bottom(engine.follow_tail);

    if let Some(y) = engine.requested_scroll_y.take() {
        scroll_area = scroll_area.vertical_scroll_offset(y);
    }
    if let Some(x) = engine.requested_scroll_x.take() {
        scroll_area = scroll_area.horizontal_scroll_offset(x);
    }

    let html_renderer = |ui: &mut egui::Ui, html: &str| {
        let converted = crate::html_converter::html_to_markdown(html);
        ui.label(converted);
    };

    if !markdown_caches.contains_key(&engine.path) {
        markdown_caches.insert(engine.path.clone(), Default::default());
    }
    let cache = markdown_caches
        .get_mut(&engine.path)
        .expect("inserted above");
    let scroll_output = scroll_area.show(ui, |ui| {
        ui.spacing_mut().item_spacing.y = 4.0;
        egui_commonmark::CommonMarkViewer::new()
            .render_html_fn(Some(&html_renderer))
            .show(ui, cache, text);
    });

    engine.current_scroll_y = scroll_output.state.clamped_offset().y;
    engine.current_scroll_x = scroll_output.state.clamped_offset().x;
}

#[cfg(test)]
mod column_tests {
    use super::*;

    #[test]
    fn cell_spans_put_search_hits_over_rule_spans() {
        let rule = |start, end| HighlightSpan {
            start,
            end,
            style: SpanStyle::Label(1),
        };
        // "payment failed: timeout" with a label on "failed: time".
        let text = "payment failed: timeout";
        let out = cell_spans(vec![rule(8, 20)], text, "timeout");
        let ranges: Vec<(usize, usize)> = out.iter().map(|s| (s.start, s.end)).collect();
        assert_eq!(ranges, vec![(8, 16), (16, 23)]);
        assert!(matches!(out[0].style, SpanStyle::Label(1)));
        assert!(matches!(out[1].style, SpanStyle::Rule(_)));
        assert_eq!(cell_spans(vec![rule(0, 3)], "abc", "").len(), 1);
        assert_eq!(
            cell_spans(Vec::new(), "Timeout x TIMEOUT", "timeout").len(),
            2
        );
    }

    /// Where a row of the column view draws each cell's text, relative to where its
    /// cells start, laid out in a horizontal row with egui's default item spacing, as
    /// the text view draws its rows.
    fn row_cell_text_x(layout: &ColumnLayout, values: &[&str]) -> Vec<f32> {
        let fields = crate::fields::RowFields {
            shaped: true,
            partial: false,
            fields: layout
                .keys
                .iter()
                .zip(values)
                .map(|(k, v)| (k.clone(), v.to_string()))
                .collect(),
            outside: String::new(),
            message_key: None,
        };
        let font_id = egui::FontId::monospace(13.0);
        let style = CellStyle {
            font_id: &font_id,
            row_height: 18.0,
            text: Color32::WHITE,
            bg: None,
            level_colors: false,
        };
        let ctx = egui::Context::default();
        let mut start = 0.0;
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.horizontal(|ui| {
                start = ui.cursor().left();
                draw_field_cells(
                    ui,
                    layout,
                    Some(&fields),
                    "",
                    &style,
                    &CyberTheme::Tron,
                    &|_| Vec::new(),
                );
            });
        });
        // The font atlas comes back as a texture delta egui wants consumed.
        output.textures_delta.clear();
        values
            .iter()
            .map(|v| {
                output
                    .shapes
                    .iter()
                    .find_map(|s| match &s.shape {
                        egui::Shape::Text(t) if t.galley.text() == *v => Some(t.pos.x - start),
                        _ => None,
                    })
                    .unwrap_or_else(|| panic!("{v} not drawn"))
            })
            .collect()
    }

    /// The header puts each name at the left of its column, the columns side by side
    /// (`cell_rects`); a row must draw each value at the same place. Before, every
    /// cell of a row also took egui's item spacing, so column N drifted N gaps right.
    #[test]
    fn row_cells_line_up_with_the_header() {
        let layout = ColumnLayout {
            keys: vec![
                "time".into(),
                "level".into(),
                "msg_id".into(),
                "host".into(),
            ],
            widths: vec![80.0, 48.0, 64.0, 56.0],
            char_w: 8.0,
            pinned: 0,
        };
        let header: Vec<f32> = cell_rects(egui::pos2(0.0, 0.0), 18.0, &layout.widths)
            .iter()
            .map(|r| r.left())
            .collect();
        assert_eq!(header, vec![0.0, 80.0, 128.0, 192.0]);
        let row = row_cell_text_x(&layout, &["10:00", "INFO", "42", "web1"]);
        for (h, r) in header.iter().zip(&row) {
            assert!((h - r).abs() < 0.01, "header {header:?} row {row:?}");
        }
    }

    /// A pinned column stays at the left edge of the view once the row has scrolled
    /// past it; the other cells keep their places, under it.
    #[test]
    fn pinned_cells_stay_at_the_left_edge() {
        assert_eq!(pin_shift(10.0, 0.0), 0.0, "not scrolled yet");
        assert_eq!(pin_shift(-150.0, 0.0), 150.0);
        let layout = ColumnLayout {
            keys: vec!["time".into(), "level".into(), "host".into()],
            widths: vec![80.0, 48.0, 56.0],
            char_w: 8.0,
            pinned: 1,
        };
        assert_eq!(layout.pinned_width(1000.0), (1, 80.0));
        assert_eq!(
            layout.pinned_width(100.0),
            (1, 80.0),
            "the first pin always stays"
        );
        let fields = crate::fields::RowFields {
            shaped: true,
            partial: false,
            fields: vec![
                ("time".into(), "10:00".into()),
                ("level".into(), "INFO".into()),
                ("host".into(), "web1".into()),
            ],
            outside: String::new(),
            message_key: None,
        };
        let font_id = egui::FontId::monospace(13.0);
        let style = CellStyle {
            font_id: &font_id,
            row_height: 18.0,
            text: Color32::WHITE,
            bg: None,
            level_colors: false,
        };
        let ctx = egui::Context::default();
        let (mut start, mut view_left) = (0.0, 0.0);
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.horizontal(|ui| {
                start = ui.cursor().left();
                // As if scrolled 100 points right: the view starts past the first cell.
                view_left = start + 100.0;
                let clip = ui.clip_rect().with_min_x(view_left);
                ui.set_clip_rect(clip);
                draw_field_cells(
                    ui,
                    &layout,
                    Some(&fields),
                    "",
                    &style,
                    &CyberTheme::Tron,
                    &|_| Vec::new(),
                );
            });
        });
        output.textures_delta.clear();
        let x_of = |v: &str| {
            output
                .shapes
                .iter()
                .find_map(|s| match &s.shape {
                    egui::Shape::Text(t) if t.galley.text() == v => Some(t.pos.x),
                    _ => None,
                })
                .unwrap()
        };
        assert!(
            (x_of("10:00") - view_left).abs() < 0.01,
            "pinned at the edge"
        );
        assert!(
            (x_of("INFO") - (start + 80.0)).abs() < 0.01,
            "the others in place"
        );
    }
}
