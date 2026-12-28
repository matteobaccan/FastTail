// FastTail -- Ultra-fast multi-stream log monitor and tail viewer.
// Copyright (c) Matteo Baccan -- https://github.com/matteobaccan/FastTail
// SPDX-License-Identifier: MIT

use crate::ansi::{AnsiMode, AnsiStyle, StyleRun};
use crate::audio::SoundAlertPreset;
use crate::auto_highlight::{TokenKind, TokenKinds};
use crate::collapse::{badge_text, CollapseMode, CollapseState, CollapsedRow, Detector};
use crate::color::Rgba;
use crate::context_lines::{
    ContextRanges, VisibleView, BACKGROUND_REBUILD_MATCHES, MAX_CONTEXT_LINES,
};
use crate::fields::{FieldCatalogue, FieldParser, FieldSpans, ParserChoice, RowCache, RowFields};
use crate::file_source::FileSource;
use crate::log_level::LogLevel;
use crate::scan_job::{
    FilterSpec, JobSpec, ScanBatch, ScanJob, ScanKind, ScanRange, VisibleSet, MAX_FILTER_TERMS,
};
use crate::time_histogram::TimeHistogram;
use crate::wildcard::FolderSpec;
use crate::wrap_layout::{WrapAnchor, WrapScroll};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum FileEncoding {
    #[default]
    Utf8,
    Ascii,
    Ansi,
    UnicodeLe, // Unicode (UTF-16 Little Endian)
    UnicodeBe, // Unicode Big Endian (UTF-16 BE)
}

impl FileEncoding {
    pub fn name(&self) -> &'static str {
        match self {
            FileEncoding::Utf8 => "UTF-8",
            FileEncoding::Ascii => "ASCII",
            FileEncoding::Ansi => "ANSI",
            FileEncoding::UnicodeLe => "Unicode",
            FileEncoding::UnicodeBe => "Unicode BE",
        }
    }

    pub fn all() -> &'static [FileEncoding] {
        &[
            FileEncoding::Utf8,
            FileEncoding::Ascii,
            FileEncoding::Ansi,
            FileEncoding::UnicodeLe,
            FileEncoding::UnicodeBe,
        ]
    }

    /// The encoding whose `name()` is `name` (case-insensitive), used by session files.
    pub fn from_name(name: &str) -> Option<FileEncoding> {
        Self::all()
            .iter()
            .copied()
            .find(|e| e.name().eq_ignore_ascii_case(name.trim()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ViewMode {
    #[default]
    Text,
    Hex,
    Markdown,
    Filtered,
    /// x86 machine code (openspec/changes/disassembly-view), read by byte offset.
    Asm,
}

impl ViewMode {
    /// The views that read bytes rather than lines (HEX and ASM): their search steps
    /// through byte hits.
    pub fn is_bytes(self) -> bool {
        matches!(self, ViewMode::Hex | ViewMode::Asm)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum SizeUnit {
    #[default]
    Bytes,
    MB,
    GB,
    Hex,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HighlightStyle {
    pub fg: Rgba,
    pub bg: Rgba,
    pub bold: bool,
    pub italic: bool,
}

/// Upper bound on painted spans per row: bounds the layout work on pathological lines.
pub const MAX_ROW_SPANS: usize = 64;

/// Timestamp of a line that has none and inherits none (before the first timed line).
pub const NO_TIMESTAMP: i64 = i64::MIN;

/// A line is out of order when its timestamp is this much earlier than the line above's
/// (`out_of_order_tolerance_ms`; 0 turns the marks off).
pub const DEFAULT_OUT_OF_ORDER_TOLERANCE_MS: i64 = 1000;
/// Out-of-order lines listed at most; the others are only counted.
pub const MAX_OUT_OF_ORDER: usize = 1_000_000;
/// Lines timed per call of `fill_timestamps`, the unit `ensure_timestamps` loops over.
pub const TIMESTAMP_FILL_BUDGET: usize = 200_000;
/// Below this share of timed lines that can be placed in time (a timestamp of their own
/// or inherited) the file is not one we can read times from, and the time controls say so.
pub const MIN_TIMESTAMP_RATE: f32 = 0.5;
/// Lines to look at before trusting the rate above (a header of untimed banner lines
/// must not disable the controls for the whole file).
pub const TIMESTAMP_RATE_SAMPLE: usize = 200;
/// Visible lines scanned for the time span of an out-of-order log.
pub const MAX_SPAN_SCAN: usize = 100_000;
/// Lines looked at from each end of the view for the time span before the cache is
/// built: enough to step over a stack trace, few enough to stay free per frame.
pub const SPAN_PROBE_LINES: usize = 256;

/// What the time delta column shows on a row (see `TailEngine::row_time_delta`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeDelta {
    /// Nothing: a continuation line, the first visible row, or no known time.
    Blank,
    /// The row, or the anchor it is measured from, has not been timed yet.
    Pending,
    /// The row is the time anchor itself.
    Anchor,
    /// Signed milliseconds from the previous visible row, or from the anchor when one is
    /// set.
    Millis(i64),
}

/// Style of a painted span: a captures-only rule's style, preset colour `1..=9` of a
/// quick label, the SGR attributes of an ANSI-coloured run, or the kind of an automatic
/// token (the last three resolved by the theme in the renderer).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SpanStyle {
    Rule(HighlightStyle),
    Label(u8),
    Ansi(AnsiStyle),
    Token(TokenKind),
}

/// A byte range `[start, end)` of a row painted with its own style.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HighlightSpan {
    pub start: usize,
    pub end: usize,
    pub style: SpanStyle,
}

/// Result of the span evaluation of a row: the painted spans (sorted, non-overlapping,
/// at most `MAX_ROW_SPANS`) and the style of the remaining bytes when a whole-row rule
/// matched (`None` leaves them in the default style, or the level palette).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SpanHighlight {
    pub spans: Vec<HighlightSpan>,
    pub rest: Option<HighlightStyle>,
}

/// A row as the text view draws it (see `TailEngine::get_row`): the text of the line
/// (without its escape sequences in render and strip modes), its ANSI style runs in
/// render mode, and whether raw mode draws its `ESC` bytes as `␛`.
#[derive(Debug, Clone, PartialEq)]
pub struct RowText {
    pub line: String,
    pub ansi: Vec<StyleRun>,
    pub visible_escapes: bool,
}

impl RowText {
    /// The text to lay out and `spans` in its offsets: the line itself, or in raw mode the
    /// line with `␛` glyphs and the spans shifted past them.
    pub fn display(&self, spans: Option<SpanHighlight>) -> (Cow<'_, str>, Option<SpanHighlight>) {
        if !self.visible_escapes {
            return (Cow::Borrowed(&self.line), spans);
        }
        let spans = spans.map(|mut highlight| {
            let mut offsets: Vec<&mut usize> = highlight
                .spans
                .iter_mut()
                .flat_map(|sp| {
                    let HighlightSpan { start, end, .. } = sp;
                    [start, end]
                })
                .collect();
            crate::ansi::shift_for_visible_escapes(&self.line, &mut offsets);
            highlight
        });
        (crate::ansi::visible_escapes(&self.line), spans)
    }
}

/// An ad-hoc colour label (Ctrl+Shift+1..9): case-insensitive plain text painted with
/// preset colour `color` (1..=9) in every stream. Lives in memory only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickLabel {
    pub text: String,
    pub color: u8,
}

impl QuickLabel {
    /// Creates, recolours or removes the label for `text`: a label with the same text and
    /// colour is removed, one with another colour takes `color`, otherwise it is added.
    /// Returns `false` when `text` is blank and nothing changed.
    pub fn toggle(labels: &mut Vec<QuickLabel>, text: &str, color: u8) -> bool {
        let text = text.trim();
        if text.is_empty() || !(1..=9).contains(&color) {
            return false;
        }
        if let Some(pos) = labels.iter().position(|l| {
            l.text.eq_ignore_ascii_case(text) || l.text.to_lowercase() == text.to_lowercase()
        }) {
            if labels[pos].color == color {
                labels.remove(pos);
            } else {
                labels[pos].color = color;
            }
        } else {
            labels.push(QuickLabel {
                text: text.to_string(),
                color,
            });
        }
        true
    }
}

/// Bounds of a selection highlight token, in bytes.
pub const MIN_TOKEN_BYTES: usize = 2;
pub const MAX_TOKEN_BYTES: usize = 256;
/// Outlines drawn per row at most: bounds the painting on a row of repeated tokens.
pub const MAX_TOKEN_OUTLINES: usize = 64;

/// A character a selection highlight token is made of: letters, digits and `_ . : / @ - %`.
fn is_token_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '.' | ':' | '/' | '@' | '-' | '%')
}

/// The token around byte `at` of `text` (a double-click): the longest run of token
/// characters touching `at` (the character at `at`, or the one before it when the pointer
/// is just past a word), trailing `.` and `:` removed, `None` unless 2 to 256 bytes long.
pub fn token_at(text: &str, at: usize) -> Option<(usize, usize)> {
    let at = at.min(text.len());
    if !text.is_char_boundary(at) {
        return None;
    }
    let after = text[at..].chars().next().filter(|c| is_token_char(*c));
    let seed = match after {
        Some(_) => at,
        None => {
            let (i, c) = text[..at].char_indices().next_back()?;
            if !is_token_char(c) {
                return None;
            }
            i
        }
    };
    let start = text[..seed]
        .char_indices()
        .rev()
        .take_while(|(_, c)| is_token_char(*c))
        .last()
        .map_or(seed, |(i, _)| i);
    let mut end = text[seed..]
        .char_indices()
        .find(|(_, c)| !is_token_char(*c))
        .map_or(text.len(), |(i, _)| seed + i);
    while end > start && matches!(text.as_bytes()[end - 1], b'.' | b':') {
        end -= 1;
    }
    (MIN_TOKEN_BYTES..=MAX_TOKEN_BYTES)
        .contains(&(end - start))
        .then_some((start, end))
}

/// Byte ranges of the exact, case-sensitive, non-overlapping occurrences of `token` in
/// `text`, at most `MAX_TOKEN_OUTLINES`.
pub fn token_occurrences(text: &str, token: &str) -> Vec<(usize, usize)> {
    if token.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let finder = memchr::memmem::Finder::new(token.as_bytes());
    let mut from = 0;
    while let Some(pos) = finder.find(&text.as_bytes()[from..]) {
        let start = from + pos;
        out.push((start, start + token.len()));
        if out.len() >= MAX_TOKEN_OUTLINES {
            break;
        }
        from = start + token.len();
    }
    out
}

/// `text` with `start..end` replaced by `with`, and `spans` (computed on `text`) moved
/// to match: spans before the range stay, spans after it shift by the change of length,
/// the parts inside the range are dropped (the time display of a row).
pub fn replace_with_spans(
    text: &str,
    spans: Option<SpanHighlight>,
    start: usize,
    end: usize,
    with: &str,
) -> (String, Option<SpanHighlight>) {
    let mut out = String::with_capacity(text.len() + with.len());
    out.push_str(&text[..start]);
    out.push_str(with);
    out.push_str(&text[end..]);
    let new_end = start + with.len();
    let spans = spans.map(|mut highlight| {
        let mut moved = Vec::with_capacity(highlight.spans.len());
        for sp in highlight.spans {
            if sp.end <= start {
                moved.push(sp);
                continue;
            }
            if sp.start < start {
                moved.push(HighlightSpan { end: start, ..sp });
            }
            if sp.end > end {
                moved.push(HighlightSpan {
                    start: sp.start.max(end) - end + new_end,
                    end: sp.end - end + new_end,
                    ..sp
                });
            }
        }
        highlight.spans = moved;
        highlight
    });
    (out, spans)
}

/// Frame time a rule walk may take before it goes on in the next frame.
pub const RULE_SEEK_BUDGET: std::time::Duration = std::time::Duration::from_millis(4);

/// A walk over the visible lines towards the next (or previous) line a highlight rule
/// matches, from the row after (before) the start, wrapping once.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RuleSeek {
    rule: usize,
    forward: bool,
    /// Visible position tested next.
    next: usize,
    /// Positions still to test before the whole view has been walked.
    remaining: usize,
    /// The walk went past the end (or the start) of the view.
    wrapped: bool,
}

/// Why `F4` could not start a walk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleNavError {
    /// No navigation rule, and no enabled rule matches the row the walk starts from.
    NoRuleOnRow,
    /// The stream shows no line.
    Empty,
}

/// Outcome of a step of a rule walk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleSeekStep {
    /// The line was found (and the view asked to show it); `wrapped` when the walk went
    /// round the end of the view.
    Found { line: usize, wrapped: bool },
    /// Out of time: the walk goes on in the next frame.
    Pending,
    /// The whole view was walked: no line matches the rule.
    NotFound,
}

/// Cap on queued external-tool hits per stream (see `TailEngine::collect_tool_hits`).
pub const MAX_PENDING_TOOL_HITS: usize = 256;
/// Notification hits a stream keeps for the app at most.
pub const MAX_PENDING_NOTIFY_HITS: usize = 64;

/// Longest bookmark note, in characters (see `normalize_note`).
pub const MAX_NOTE_CHARS: usize = 200;
/// Default and bounds of the `auto_bookmark_max` setting: automatic bookmarks kept per
/// stream. 16 bytes per entry plus the tree nodes: about 0.4 MB at the default.
pub const DEFAULT_AUTO_BOOKMARK_MAX: usize = 10_000;
pub const MIN_AUTO_BOOKMARK_MAX: usize = 100;
pub const MAX_AUTO_BOOKMARK_MAX: usize = 100_000;
/// Sounds kept for a front end that does not play them (see `TailEngine::take_sounds`).
pub const MAX_PENDING_SOUNDS: usize = 8;

/// A bookmark note as it is kept: line breaks and tabs become spaces, the ends are
/// trimmed, and at most `MAX_NOTE_CHARS` characters are kept.
pub fn normalize_note(text: &str) -> String {
    let flat: String = text
        .chars()
        .map(|c| {
            if matches!(c, '\n' | '\r' | '\t') {
                ' '
            } else {
                c
            }
        })
        .collect();
    flat.trim().chars().take(MAX_NOTE_CHARS).collect()
}

/// A JSON row's tree, or why it has none.
pub type JsonTreeResult = Result<crate::json_tree::Tree, crate::json_tree::NoTree>;

/// Trees of expanded JSON rows kept at once.
const JSON_TREES_KEPT: usize = 64;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HighlightRule {
    pub pattern: String,
    pub is_regex: bool,
    #[serde(default)]
    pub case_sensitive: bool,
    pub fg_color: [u8; 3],
    pub bg_color: [u8; 3],
    #[serde(default)]
    pub bold: bool,
    #[serde(default)]
    pub italic: bool,
    #[serde(default)]
    pub sound_alert: SoundAlertPreset,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Regex rules only: paint the captured groups (the whole match without groups)
    /// instead of the whole row.
    #[serde(default)]
    pub captures_only: bool,
    /// "Bookmark matching lines": every line the rule matches carries an automatic
    /// bookmark, whatever the rule's colours (see `TailEngine::is_auto_bookmark`).
    #[serde(default)]
    pub auto_bookmark: bool,
    /// "Notify": a desktop notification when the rule matches an appended line (see
    /// `notifications`).
    #[serde(default)]
    pub notify: bool,
}

impl HighlightRule {
    pub fn new(pattern: &str, fg: [u8; 3], bg: [u8; 3], is_regex: bool) -> Self {
        Self {
            pattern: pattern.to_string(),
            is_regex,
            case_sensitive: false,
            fg_color: fg,
            bg_color: bg,
            bold: false,
            italic: false,
            sound_alert: SoundAlertPreset::None,
            enabled: true,
            captures_only: false,
            auto_bookmark: false,
            notify: false,
        }
    }

    /// A regex rule painting only its captured groups.
    pub fn captures(pattern: &str, fg: [u8; 3], bg: [u8; 3]) -> Self {
        let mut rule = Self::new(pattern, fg, bg, true);
        rule.captures_only = true;
        rule
    }

    /// The rule's colours and attributes as the views paint them.
    pub fn style(&self) -> HighlightStyle {
        HighlightStyle {
            fg: Rgba::from_rgb(self.fg_color[0], self.fg_color[1], self.fg_color[2]),
            bg: Rgba::from_rgb(self.bg_color[0], self.bg_color[1], self.bg_color[2]),
            bold: self.bold,
            italic: self.italic,
        }
    }

    pub fn with_style(
        pattern: &str,
        fg: [u8; 3],
        bg: [u8; 3],
        is_regex: bool,
        bold: bool,
        italic: bool,
    ) -> Self {
        Self {
            pattern: pattern.to_string(),
            is_regex,
            case_sensitive: false,
            fg_color: fg,
            bg_color: bg,
            bold,
            italic,
            sound_alert: SoundAlertPreset::None,
            enabled: true,
            captures_only: false,
            auto_bookmark: false,
            notify: false,
        }
    }

    pub fn with_alert(
        pattern: &str,
        fg: [u8; 3],
        bg: [u8; 3],
        is_regex: bool,
        sound_alert: SoundAlertPreset,
    ) -> Self {
        Self {
            pattern: pattern.to_string(),
            is_regex,
            case_sensitive: false,
            fg_color: fg,
            bg_color: bg,
            bold: false,
            italic: false,
            sound_alert,
            enabled: true,
            captures_only: false,
            auto_bookmark: false,
            notify: false,
        }
    }
}

/// Upper bound on the stored line hits of a search: 8 bytes each, so at most 8 MB per
/// stream. Past it the search keeps counting (`search_total`) without storing.
pub const MAX_SEARCH_MATCHES: usize = 1_000_000;

/// How often a live time window (a relative side such as `-15m`) is re-read.
pub const LIVE_WINDOW_PERIOD: Duration = Duration::from_secs(5);
/// Least time between two full refilters of a live window that cannot slide in place.
pub const LIVE_FULL_REFRESH: Duration = Duration::from_secs(60);

/// A character selection inside one row: byte offsets `anchor` (where it started) and
/// `head` (where it ends now) into `text`, the row as the view showed it (ANSI handled,
/// long lines cut, timestamps as displayed). An empty one is a caret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CharSelection {
    pub line: usize,
    pub anchor: usize,
    pub head: usize,
    pub text: String,
}

/// How a caret key moves the head of a character selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaretStep {
    Left,
    Right,
    WordLeft,
    WordRight,
    Home,
    End,
}

impl CharSelection {
    /// A selection of `range` (byte offsets, clamped to character boundaries) of `text`.
    pub fn new(line: usize, text: String, anchor: usize, head: usize) -> Self {
        let clamp = |at: usize| {
            let mut at = at.min(text.len());
            while !text.is_char_boundary(at) {
                at -= 1;
            }
            at
        };
        let (anchor, head) = (clamp(anchor), clamp(head));
        Self {
            line,
            anchor,
            head,
            text,
        }
    }

    pub fn range(&self) -> std::ops::Range<usize> {
        self.anchor.min(self.head)..self.anchor.max(self.head)
    }

    /// The selected text; empty for a caret.
    pub fn selected(&self) -> &str {
        &self.text[self.range()]
    }

    pub fn is_empty(&self) -> bool {
        self.anchor == self.head
    }

    /// Moves the head (the anchor stays): one character, one word (letters, digits and
    /// `_`; the gaps between words are skipped), or to the start / end of the row.
    pub fn move_head(&mut self, step: CaretStep) {
        let text = &self.text;
        let is_word = |c: char| c.is_alphanumeric() || c == '_';
        let before = |at: usize| text[..at].chars().next_back();
        let after = |at: usize| text[at..].chars().next();
        let mut at = self.head;
        match step {
            CaretStep::Left => {
                if let Some(c) = before(at) {
                    at -= c.len_utf8();
                }
            }
            CaretStep::Right => {
                if let Some(c) = after(at) {
                    at += c.len_utf8();
                }
            }
            CaretStep::WordLeft => {
                while let Some(c) = before(at).filter(|c| !is_word(*c)) {
                    at -= c.len_utf8();
                }
                while let Some(c) = before(at).filter(|c| is_word(*c)) {
                    at -= c.len_utf8();
                }
            }
            CaretStep::WordRight => {
                while let Some(c) = after(at).filter(|c| !is_word(*c)) {
                    at += c.len_utf8();
                }
                while let Some(c) = after(at).filter(|c| is_word(*c)) {
                    at += c.len_utf8();
                }
            }
            CaretStep::Home => at = 0,
            CaretStep::End => at = text.len(),
        }
        self.head = at;
    }
}

/// A time field counted back from now: `-15m`, `-1h30m`, `now`.
pub fn is_relative_time(text: &str) -> bool {
    crate::timestamp::parse_relative(text, 0).is_some()
}
/// Upper bound on the byte-level hits of the HEX view.
pub const MAX_BYTE_MATCHES: usize = 20_000;
/// Lines per bucket of the ERROR / FATAL counts kept beside the level cache.
pub const ERROR_BLOCK_LINES: usize = 4096;

/// Outcome of a synchronous line search: the hits listed (at most the limit), every hit
/// counted, and the last line counted.
#[derive(Debug, Default)]
struct LineHits {
    lines: Vec<usize>,
    total: usize,
    last: Option<usize>,
    /// Multi-line mode: the last line of each listed hit, and the hits too long to report.
    ends: Vec<usize>,
    skipped: usize,
}

/// How many of the `total` counted hits lie at or after line `start`, which a rescan
/// from `start` replaces. `keep` of the `stored` listed hits are before `start`; the hits
/// counted past the cap all follow the listed ones, and `last_counted` bounds the last of
/// them (`exact` when it is that line). `None` when the answer is not known: the list is
/// capped, every listed hit is before `start`, and counted-only hits may sit on both
/// sides of it.
fn counted_hits_from(
    start: usize,
    keep: usize,
    stored: usize,
    total: usize,
    last_counted: usize,
    exact: bool,
) -> Option<usize> {
    if total <= stored {
        return Some(stored - keep);
    }
    if keep < stored {
        // A listed hit is at or after `start`, so every counted-only hit is too.
        return Some(total - keep);
    }
    if last_counted < start {
        Some(0)
    } else if exact && last_counted == start {
        // The counted hits are distinct lines, and the last one is `start` itself.
        Some(1)
    } else {
        None
    }
}

/// Whether a cached level byte is ERROR or FATAL (the levels the overview strip marks).
pub fn is_error_level(v: u8) -> bool {
    v == LogLevel::Error as u8 || v == LogLevel::Fatal as u8
}

/// Sets the first row of a term list, adding it when the list is empty.
fn set_first_term(terms: &mut Vec<String>, text: &str) {
    match terms.first_mut() {
        Some(first) => *first = text.to_string(),
        None => terms.push(text.to_string()),
    }
}

/// Non-empty terms after the first row.
fn non_empty_after_first(terms: &[String]) -> usize {
    terms.iter().skip(1).filter(|t| !t.is_empty()).count()
}

/// Bytes read per step by sequential scans (indexing, byte search).
const SCAN_CHUNK: usize = 1024 * 1024;
/// A single line longer than this is shown truncated, with a marker.
pub const MAX_LINE_BYTES: usize = 1024 * 1024;
/// Rendered Markdown needs the whole text: larger files stay in text mode.
pub const MARKDOWN_MAX_BYTES: u64 = 1024 * 1024;
/// Files larger than this run filters and search on a worker thread.
pub const JOB_THRESHOLD_BYTES: u64 = 16 * 1024 * 1024;
/// Files larger than this build their line index on a worker thread.
pub const INDEX_JOB_THRESHOLD_BYTES: u64 = 256 * 1024 * 1024;
/// Bytes remembered at the head and at the indexed end to recognise rewrites.
const FINGERPRINT_LEN: usize = 64;
/// Bytes the encoding and binary detection look at.
pub const ENCODING_SAMPLE_BYTES: u64 = 512;
/// Marker appended to a line cut at `MAX_LINE_BYTES`.
pub const TRUNCATED_LINE_MARKER: &str = " …[line truncated]";

/// Decodes one raw line (bytes between two offsets, newline included) in `encoding`,
/// dropping the trailing newline / CR LF unless the line was cut by the length cap.
pub(crate) fn decode_line(bytes: &[u8], encoding: FileEncoding, truncated: bool) -> String {
    let mut s = decode_content(bytes, encoding, truncated);
    if truncated {
        s.push_str(TRUNCATED_LINE_MARKER);
    }
    s
}

/// `decode_line` for a stream whose text features see the line without its escape
/// sequences (`strip`): they are removed before the truncation marker is appended, so a
/// sequence cut by the length cap cannot swallow the marker.
pub(crate) fn decode_line_ansi(
    bytes: &[u8],
    encoding: FileEncoding,
    truncated: bool,
    strip: bool,
) -> String {
    if !strip {
        return decode_line(bytes, encoding, truncated);
    }
    let mut s = crate::ansi::strip_owned(decode_content(bytes, encoding, truncated));
    if truncated {
        s.push_str(TRUNCATED_LINE_MARKER);
    }
    s
}

/// The decoded text of a raw line, without the truncation marker.
fn decode_content(bytes: &[u8], encoding: FileEncoding, truncated: bool) -> String {
    match encoding {
        FileEncoding::Utf8 => {
            let end = if truncated {
                bytes.len()
            } else {
                trim_newline_1(bytes)
            };
            String::from_utf8_lossy(&bytes[..end]).into_owned()
        }
        FileEncoding::Ascii => {
            let end = if truncated {
                bytes.len()
            } else {
                trim_newline_1(bytes)
            };
            bytes[..end]
                .iter()
                .map(|&b| if b <= 127 { b as char } else { '?' })
                .collect()
        }
        FileEncoding::Ansi => {
            let end = if truncated {
                bytes.len()
            } else {
                trim_newline_1(bytes)
            };
            bytes[..end].iter().map(|&b| b as char).collect()
        }
        FileEncoding::UnicodeLe | FileEncoding::UnicodeBe => {
            let le = encoding == FileEncoding::UnicodeLe;
            let end = if truncated {
                bytes.len() & !1
            } else {
                trim_newline_2(bytes, le)
            };
            let units = bytes[..end].as_chunks::<2>().0.iter().map(|c| {
                if le {
                    u16::from_le_bytes([c[0], c[1]])
                } else {
                    u16::from_be_bytes([c[0], c[1]])
                }
            });
            char::decode_utf16(units)
                .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
                .collect()
        }
    }
}

/// Bytes `text` (decoded from the file) takes in the file in `encoding`, used to turn an
/// offset inside a decoded line back into a file offset.
fn encoded_len(text: &str, encoding: FileEncoding) -> usize {
    match encoding {
        FileEncoding::Utf8 => text.len(),
        FileEncoding::Ascii | FileEncoding::Ansi => text.chars().count(),
        FileEncoding::UnicodeLe | FileEncoding::UnicodeBe => {
            text.chars().map(char::len_utf16).sum::<usize>() * 2
        }
    }
}

/// End of the line content for single-byte encodings: strips `\n` and a preceding `\r`.
pub(crate) fn trim_newline_1(bytes: &[u8]) -> usize {
    let mut end = bytes.len();
    if end > 0 && bytes[end - 1] == b'\n' {
        end -= 1;
        if end > 0 && bytes[end - 1] == b'\r' {
            end -= 1;
        }
    }
    end
}

/// End of the line content for UTF-16: strips the newline and a preceding CR (2 bytes each).
fn trim_newline_2(bytes: &[u8], le: bool) -> usize {
    let (nl, cr): ([u8; 2], [u8; 2]) = if le {
        ([0x0A, 0x00], [0x0D, 0x00])
    } else {
        ([0x00, 0x0A], [0x00, 0x0D])
    };
    let mut end = bytes.len() & !1;
    if end >= 2 && bytes[end - 2..end] == nl {
        end -= 2;
        if end >= 2 && bytes[end - 2..end] == cr {
            end -= 2;
        }
    }
    end
}

/// Result of a go-to-line request (see `TailEngine::resolve_goto`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GotoTarget {
    /// The requested line after clamping (0-based).
    pub requested: usize,
    /// The line the view will actually show (0-based).
    pub line: usize,
    /// True when `requested` is hidden by the filters and `line` was substituted.
    pub hidden: bool,
    /// True when the input is a time and the stream is still being timed in the
    /// background: nothing to scroll to yet, the jump happens when timing finishes (see
    /// `TailEngine::take_goto_time_result`). `requested` and `line` mean nothing then.
    pub waiting: bool,
}

/// Whether a line timed at `millis` falls inside the window `[from, to]` (either side
/// open when `None`). A line with no timestamp cannot be placed in time and is outside.
pub fn time_window_contains(millis: Option<i64>, from: Option<i64>, to: Option<i64>) -> bool {
    let Some(millis) = millis else {
        return false;
    };
    from.is_none_or(|from| millis >= from) && to.is_none_or(|to| millis <= to)
}

/// The part of the view a stream's search covers. Lines outside it stay visible but are
/// not hits: not counted, not listed, not reached by `F3`. Not persisted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum SearchScope {
    /// Every visible line (the default).
    #[default]
    All,
    /// Lines `first..=last` (0-based); `last: None` runs to the end and grows with the file.
    Lines { first: usize, last: Option<usize> },
    /// The lines timed inside `from..=to`, typed as in the time range popup; an empty
    /// side is open. Read on the stream's display clock once it is timed.
    Time { from: String, to: String },
}

impl SearchScope {
    pub fn is_all(&self) -> bool {
        matches!(self, SearchScope::All)
    }

    /// Parses a typed line range, 1-based as the line numbers are shown: `1200-5000`,
    /// `1200-` (to the end), `-5000` (from the start) or a single `1200`. Thousands
    /// separators (`,` `.` `'` `_` and spaces) are ignored.
    pub fn parse_lines(text: &str) -> Option<SearchScope> {
        let number = |s: &str| -> Option<Option<usize>> {
            let digits: String = s
                .chars()
                .filter(|c| !matches!(c, ',' | '.' | '\'' | '_' | ' ' | '\u{a0}'))
                .collect();
            if digits.is_empty() {
                return Some(None);
            }
            let n: usize = digits.parse().ok()?;
            (n >= 1).then(|| Some(n - 1))
        };
        let text = text.trim();
        if text.is_empty() {
            return None;
        }
        let (first, last) = match text.split_once(['-', '–', '…']) {
            Some((a, b)) => match (number(a)?, number(b)?) {
                (None, None) => return None,
                sides => sides,
            },
            None => {
                let n = number(text)??;
                (Some(n), Some(n))
            }
        };
        let first = first.unwrap_or(0);
        if last.is_some_and(|last| last < first) {
            return None;
        }
        Some(SearchScope::Lines { first, last })
    }
}

/// A time window entered before the stream was fully timed, applied once it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingWindow {
    /// Re-read the two time fields: a bare `14:02` belongs to the day of the first
    /// timestamp, known only once the head of the file has been timed.
    Texts,
    /// A window given in milliseconds (`set_time_range`).
    Range(Option<i64>, Option<i64>),
}

/// Efficient case-insensitive substring search via callback.
/// Invokes `on_match(start, end)` for every non-overlapping match.
/// Returning `false` from `on_match` halts the search early.
pub(crate) fn find_case_insensitive_cb(
    haystack: &str,
    needle_lower: &str,
    mut on_match: impl FnMut(usize, usize) -> bool,
) {
    if needle_lower.is_empty() {
        return;
    }
    if needle_lower.is_ascii() {
        let h = haystack.as_bytes();
        let n = needle_lower.as_bytes();
        let n_len = n.len();
        if n_len == 0 || n_len > h.len() {
            return;
        }

        // SIMD-accelerated ASCII case-insensitive search:
        // Scans rapidly using memchr / memchr2 on the first character's byte variants.
        // In UTF-8, ASCII bytes (0..127) never overlap with multi-byte sequence bytes (128..255),
        // so checking haystack.is_ascii() upfront is unnecessary overhead.
        let first_lower = n[0].to_ascii_lowercase();
        let first_upper = first_lower.to_ascii_uppercase();

        if n_len == 1 {
            if first_lower == first_upper {
                for pos in memchr::memchr_iter(first_lower, h) {
                    if !on_match(pos, pos + 1) {
                        return;
                    }
                }
            } else {
                let mut curr = 0;
                while curr < h.len() {
                    match memchr::memchr2(first_lower, first_upper, &h[curr..]) {
                        Some(rel) => {
                            let pos = curr + rel;
                            if !on_match(pos, pos + 1) {
                                return;
                            }
                            curr = pos + 1;
                        }
                        None => break,
                    }
                }
            }
            return;
        }

        let max_pos = h.len() - n_len;
        let mut i = 0;

        if first_lower == first_upper {
            while i <= max_pos {
                match memchr::memchr(first_lower, &h[i..=max_pos]) {
                    Some(rel) => {
                        i += rel;
                        if h[i..i + n_len].eq_ignore_ascii_case(n) {
                            if !on_match(i, i + n_len) {
                                return;
                            }
                            i += n_len;
                        } else {
                            i += 1;
                        }
                    }
                    None => break,
                }
            }
        } else {
            while i <= max_pos {
                match memchr::memchr2(first_lower, first_upper, &h[i..=max_pos]) {
                    Some(rel) => {
                        i += rel;
                        if h[i..i + n_len].eq_ignore_ascii_case(n) {
                            if !on_match(i, i + n_len) {
                                return;
                            }
                            i += n_len;
                        } else {
                            i += 1;
                        }
                    }
                    None => break,
                }
            }
        }
        return;
    }
    // Lower-casing can change byte lengths: keep a map from each byte of the lowered
    // text back to the start and end offsets of the original character.
    let mut lowered = String::with_capacity(haystack.len());
    let mut starts = Vec::with_capacity(haystack.len());
    let mut ends = Vec::with_capacity(haystack.len());
    for (idx, ch) in haystack.char_indices() {
        let before = lowered.len();
        for lc in ch.to_lowercase() {
            lowered.push(lc);
        }
        for _ in before..lowered.len() {
            starts.push(idx);
            ends.push(idx + ch.len_utf8());
        }
    }
    let mut from = 0;
    while let Some(pos) = lowered[from..].find(needle_lower) {
        let s = from + pos;
        let e = s + needle_lower.len();
        if !on_match(starts[s], ends[e - 1]) {
            break;
        }
        from = e;
    }
}

/// The query of a stream's Query tab: its text, the parsed query waiting for the view to
/// settle, the running scan, and the result (`None` while it runs).
pub struct QueryState {
    pub text: String,
    pending: Option<Arc<crate::query::Query>>,
    job: Option<ScanJob>,
    pub progress: f32,
    pub result: Option<Result<crate::query::Table, crate::query::QueryError>>,
    /// Bumped when the result changes.
    pub generation: u64,
}

impl QueryState {
    /// Whether the query is still running (or waits to start).
    pub fn running(&self) -> bool {
        self.job.is_some() || self.pending.is_some()
    }
}

/// How the stream search reads its query.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum SearchMode {
    /// Plain text, whatever the case (the default).
    #[default]
    Text,
    /// A regular expression matched against each visible line (case per `Aa`).
    Regex,
    /// A regular expression matched against the visible lines joined with `\n`, so a hit
    /// may cover several lines (see `multiline_search`).
    Multiline,
}

impl SearchMode {
    /// The name saved in sessions (`search_mode=`); text is not written.
    pub fn saved_name(self) -> &'static str {
        match self {
            SearchMode::Text => "text",
            SearchMode::Regex => "regex",
            SearchMode::Multiline => "multiline",
        }
    }

    /// Whether the query is a regex (either regex mode).
    pub fn is_regex(self) -> bool {
        self != SearchMode::Text
    }

    pub fn from_saved(name: &str) -> Self {
        match name {
            "regex" => SearchMode::Regex,
            "multiline" => SearchMode::Multiline,
            _ => SearchMode::Text,
        }
    }
}

/// The compiled search query: lower-cased text or a regex.
#[derive(Debug, Clone)]
pub enum SearchMatcher {
    Text(String),
    Regex(regex::Regex),
    /// A multi-line regex (`^` / `$` per line); matched over joined lines by
    /// `multiline_search::Scanner`, and over one line for the tint of its text.
    Multiline(regex::Regex),
}

impl SearchMatcher {
    /// The matcher of `query` in `mode`; an invalid regex is `Err` with its message.
    pub fn build(query: &str, mode: SearchMode, case_sensitive: bool) -> Result<Self, String> {
        match mode {
            SearchMode::Text => Ok(SearchMatcher::Text(query.to_lowercase())),
            SearchMode::Regex => regex::RegexBuilder::new(query)
                .case_insensitive(!case_sensitive)
                .size_limit(1 << 23)
                .build()
                .map(SearchMatcher::Regex)
                .map_err(|e| e.to_string()),
            SearchMode::Multiline => {
                crate::multiline_search::build(query, case_sensitive).map(SearchMatcher::Multiline)
            }
        }
    }

    pub fn is_match(&self, line: &str) -> bool {
        match self {
            SearchMatcher::Text(lower) => contains_case_insensitive(line, lower),
            SearchMatcher::Regex(re) | SearchMatcher::Multiline(re) => re.is_match(line),
        }
    }

    /// Byte ranges of the hits in `text` (non-overlapping, empty matches left out), at
    /// most `max`.
    pub fn ranges(&self, text: &str, max: usize) -> Vec<(usize, usize)> {
        match self {
            SearchMatcher::Text(lower) => {
                let mut out = Vec::new();
                if !lower.is_empty() {
                    find_case_insensitive_cb(text, lower, |s, e| {
                        out.push((s, e));
                        out.len() < max
                    });
                }
                out
            }
            SearchMatcher::Regex(re) | SearchMatcher::Multiline(re) => re
                .find_iter(text)
                .filter(|m| !m.is_empty())
                .take(max)
                .map(|m| (m.start(), m.end()))
                .collect(),
        }
    }
}

/// Efficient case-insensitive substring search.
/// Byte ranges of every non-overlapping, case-insensitive occurrence of `needle_lower`
/// (already lower-cased) in `haystack`.
pub fn find_case_insensitive(haystack: &str, needle_lower: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    find_case_insensitive_cb(haystack, needle_lower, |s, e| {
        out.push((s, e));
        true
    });
    out
}

pub(crate) fn contains_case_insensitive(haystack: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if needle_lower.is_ascii() {
        let h_bytes = haystack.as_bytes();
        let n_bytes = needle_lower.as_bytes();
        let n_len = n_bytes.len();
        if n_len > h_bytes.len() {
            return false;
        }

        let first_lower = n_bytes[0].to_ascii_lowercase();
        let first_upper = first_lower.to_ascii_uppercase();

        if n_len == 1 {
            return if first_lower == first_upper {
                memchr::memchr(first_lower, h_bytes).is_some()
            } else {
                memchr::memchr2(first_lower, first_upper, h_bytes).is_some()
            };
        }

        let max_pos = h_bytes.len() - n_len;
        let mut curr = 0;

        if first_lower == first_upper {
            while curr <= max_pos {
                let match_rel = match memchr::memchr(first_lower, &h_bytes[curr..=max_pos]) {
                    Some(rel) => rel,
                    None => return false,
                };

                curr += match_rel;
                if h_bytes[curr..curr + n_len].eq_ignore_ascii_case(n_bytes) {
                    return true;
                }
                curr += 1;
            }
        } else {
            while curr <= max_pos {
                let match_rel =
                    match memchr::memchr2(first_lower, first_upper, &h_bytes[curr..=max_pos]) {
                        Some(rel) => rel,
                        None => return false,
                    };

                curr += match_rel;
                if h_bytes[curr..curr + n_len].eq_ignore_ascii_case(n_bytes) {
                    return true;
                }
                curr += 1;
            }
        }
        false
    } else {
        haystack.to_lowercase().contains(needle_lower)
    }
}

/// Precompiled highlight rule for fast evaluation per row.
#[derive(Debug, Clone)]
pub struct CompiledHighlight {
    pub regex: Option<Regex>,
    pub pattern_lower: String,
    pub style: HighlightStyle,
    pub enabled: bool,
    pub captures_only: bool,
    pub case_sensitive: bool,
    pub pattern: String,
    pub sound_alert: SoundAlertPreset,
    pub auto_bookmark: bool,
    pub notify: bool,
}

impl CompiledHighlight {
    /// Compiles `rule`: its regex (a pattern that does not compile has none, and the rule
    /// then matches as plain text) and its lower-case pattern.
    pub fn compile(r: &HighlightRule) -> Self {
        let regex = if r.is_regex {
            regex::RegexBuilder::new(&r.pattern)
                .case_insensitive(!r.case_sensitive)
                .build()
                .ok()
        } else {
            None
        };
        CompiledHighlight {
            regex,
            pattern_lower: r.pattern.to_lowercase(),
            style: r.style(),
            enabled: r.enabled,
            captures_only: r.captures_only,
            case_sensitive: r.case_sensitive,
            pattern: r.pattern.clone(),
            sound_alert: r.sound_alert,
            auto_bookmark: r.auto_bookmark,
            notify: r.notify,
        }
    }

    /// Whether the rule matches `line`: its regex, else the pattern as plain text, case
    /// sensitive or not. The enabled flag is the caller's business.
    pub fn is_match(&self, line: &str) -> bool {
        if let Some(re) = &self.regex {
            re.is_match(line)
        } else if self.case_sensitive {
            line.contains(&self.pattern)
        } else {
            contains_case_insensitive(line, &self.pattern_lower)
        }
    }

    /// An enabled rule with "Bookmark matching lines" and a pattern: an empty one, as a
    /// rule just added in the editor has, would bookmark every line.
    fn bookmarks_lines(&self) -> bool {
        self.enabled && self.auto_bookmark && !self.pattern.is_empty()
    }
}

/// Pieces of a span still unclaimed, kept on the stack: a row rarely splits one into more
/// than a few (the vector spills to the heap past 8).
type Pieces = smallvec::SmallVec<[(usize, usize); 8]>;

/// Adds `[start, end)` minus the bytes already claimed by `spans`; returns `true` once the
/// cap of `MAX_ROW_SPANS` is reached.
fn claim_span(spans: &mut Vec<HighlightSpan>, start: usize, end: usize, style: SpanStyle) -> bool {
    if start >= end {
        return spans.len() >= MAX_ROW_SPANS;
    }
    // Fast path: no span yet, or none overlapping `[start, end)` (the common case: runs,
    // labels and tokens rarely overlap): push it whole, without the piece lists.
    if spans.iter().all(|sp| end <= sp.start || start >= sp.end) {
        spans.push(HighlightSpan { start, end, style });
        return spans.len() >= MAX_ROW_SPANS;
    }
    // Double-buffered piece lists, swapped per claimed span, with no heap allocation in the
    // common case.
    let mut pieces: Pieces = smallvec::smallvec![(start, end)];
    let mut next_pieces = Pieces::new();
    for sp in spans.iter() {
        for (s, e) in pieces.drain(..) {
            if e <= sp.start || s >= sp.end {
                next_pieces.push((s, e));
            } else {
                if s < sp.start {
                    next_pieces.push((s, sp.start));
                }
                if e > sp.end {
                    next_pieces.push((sp.end, e));
                }
            }
        }
        std::mem::swap(&mut pieces, &mut next_pieces);
        if pieces.is_empty() {
            break;
        }
    }
    for (s, e) in pieces {
        if spans.len() >= MAX_ROW_SPANS {
            return true;
        }
        spans.push(HighlightSpan {
            start: s,
            end: e,
            style,
        });
    }
    spans.len() >= MAX_ROW_SPANS
}

/// Span evaluation of a row with `rules` (in priority order), quick `labels` (each
/// with its lower-case text) and the automatic `tokens`: see
/// `TailEngine::match_highlight_spans_with`. Shared with print mode, which has rules and
/// tokens but no labels.
pub fn highlight_spans(
    rules: &[CompiledHighlight],
    labels: &[(QuickLabel, String)],
    line: &str,
    ansi: &[StyleRun],
    tokens: TokenKinds,
) -> SpanHighlight {
    let mut out = SpanHighlight::default();
    let mut full = false;
    for ch in rules {
        if !ch.enabled {
            continue;
        }
        if ch.captures_only {
            let Some(re) = &ch.regex else {
                continue;
            };
            let style = SpanStyle::Rule(ch.style);
            for caps in re.captures_iter(line) {
                let groups = if caps.len() > 1 { 1..caps.len() } else { 0..1 };
                for g in groups {
                    if let Some(m) = caps.get(g) {
                        if m.start() < m.end() {
                            full = claim_span(&mut out.spans, m.start(), m.end(), style);
                        }
                    }
                    if full {
                        break;
                    }
                }
                if full {
                    break;
                }
            }
        } else {
            let is_match = if let Some(re) = &ch.regex {
                re.is_match(line)
            } else if ch.case_sensitive {
                line.contains(&ch.pattern)
            } else {
                contains_case_insensitive(line, &ch.pattern_lower)
            };
            if is_match {
                out.rest = Some(ch.style);
                full = true;
            }
        }
        if full {
            break;
        }
    }
    if !full {
        for (label, lower) in labels {
            find_case_insensitive_cb(line, lower, |s, e| {
                if claim_span(&mut out.spans, s, e, SpanStyle::Label(label.color)) {
                    full = true;
                    false
                } else {
                    true
                }
            });
            if full {
                break;
            }
        }
    }
    if !full {
        for run in ansi {
            if claim_span(
                &mut out.spans,
                run.start,
                run.end,
                SpanStyle::Ansi(run.style),
            ) {
                full = true;
                break;
            }
        }
    }
    if !full {
        crate::auto_highlight::scan(line, tokens, |s, e, kind| {
            !claim_span(&mut out.spans, s, e, SpanStyle::Token(kind))
        });
    }
    out.spans.sort_by_key(|s| s.start);
    out
}

/// The bookmark note being edited: the line, the text typed so far, and whether the
/// field still has to take the keyboard focus (it opens from a context menu, a frame
/// before the field exists).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteEditor {
    pub line: usize,
    pub text: String,
    pub focus: bool,
}

/// Filter and group generation, bookmark generation and the sizes of the manual,
/// automatic and dismissed bookmark sets, with the hidden bookmark found per group row.
type HiddenBookmarkCache = (
    (u64, u64, usize, usize, usize),
    HashMap<usize, Option<(usize, bool)>>,
);

/// Context ranges for a new `N` being built on a worker thread: the result, the snapshot
/// of the matches it reads (the first `covered` of `filtered_lines`; the ones found since
/// are added on arrival, and a newer `N` reuses the snapshot instead of copying the
/// matches again), and the flag that stops it. Dropping it stops the worker.
#[derive(Debug)]
struct ContextRebuild {
    rx: Receiver<Option<ContextRanges>>,
    matches: Arc<[usize]>,
    covered: usize,
    cancel: Arc<std::sync::atomic::AtomicBool>,
}

impl Drop for ContextRebuild {
    fn drop(&mut self) {
        self.cancel
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// State of "Show in context" (`TailEngine::enter_context`): the line shown and what
/// the filtered view looked like, restored by `leave_context`.
#[derive(Debug, Clone)]
struct ContextView {
    line: usize,
    saved_scroll_y: f32,
    saved_follow: bool,
    saved_selection: BTreeSet<usize>,
    saved_selection_all: bool,
    saved_anchor: Option<usize>,
}

pub struct TailEngine {
    pub path: PathBuf,
    /// On-demand access to the file: a shared handle plus a small block cache. No copy of
    /// the file lives in memory.
    pub source: FileSource,
    /// File-name pattern (`*` / `?`) of a pattern stream. `path` is then `dir/pattern`,
    /// the stable identity of the stream, and `current_file` the resolved file being
    /// tailed (`None` while nothing matches yet).
    pub pattern: Option<String>,
    /// The folder and patterns of a pattern stream (`pattern` is their `;` list).
    pub folder: Option<FolderSpec>,
    /// A file was created or renamed in the folder of a recursive pattern stream since
    /// the last scan: the next scan comes after `FOLDER_EVENT_DEBOUNCE`.
    folder_dirty: bool,
    pub current_file: Option<PathBuf>,
    /// The file being tailed was deleted: its lines stay, and the stream bar says so
    /// until a file of that name appears again (tailed from the start, as a rotation).
    pub file_removed: bool,
    /// Minimum time between two directory scans of a pattern stream (2 s; tests use 0).
    pub pattern_scan_interval: Duration,
    last_pattern_scan: Instant,
    /// Minimum time between fallback size checks via filesystem metadata (500 ms; tests use 0).
    pub size_check_interval: Duration,
    last_size_check: Instant,
    /// Name of the file the stream last switched to and when, for the stream bar notice.
    pub switch_notice: Option<(String, Instant)>,
    /// First bytes of the file and the bytes before the indexed end, used to tell a rewrite
    /// from an append (see `fingerprints_match`).
    head_fingerprint: Vec<u8>,
    tail_fingerprint: (u64, Vec<u8>),
    pub line_offsets: Vec<u64>,
    pub file_size: u64,
    pub last_modified: Option<std::time::SystemTime>,
    pub follow_tail: bool,
    pub is_watching: bool,
    pub has_new_data: bool,
    pub view_mode: ViewMode,
    pub hex_columns: usize,
    pub size_unit: SizeUnit,
    pub encoding: FileEncoding,
    /// Visible time window, either side optional (`None` = open). Applied on top of the
    /// include/exclude filters and the level filter.
    pub time_from: Option<i64>,
    pub time_to: Option<i64>,
    /// What the user typed into the two time fields, kept verbatim: the text is what the
    /// field shows, and re-reading it is how "14:02" follows the day of the log.
    pub time_from_text: String,
    pub time_to_text: String,
    /// One of the two time fields does not parse: the row says so instead of silently
    /// leaving that side open.
    pub time_range_error: bool,
    /// When a live window was last re-read, and last refiltered in full (see
    /// `slide_live_window_at`).
    live_checked_at: Instant,
    live_refiltered_at: Option<Instant>,
    /// Include terms (all must match) and exclude terms (none may match), at most
    /// `MAX_FILTER_TERMS` each; empty rows are kept for the editor and ignored. The first
    /// term of each side is the stream bar's field (`include_filter` / `exclude_filter`).
    include_terms: Vec<String>,
    /// Expression mode: the include side is `filter_expr` instead of the include terms,
    /// which are kept for the way back (`filter_mode=expr`, `filter_expr=`).
    filter_expr_mode: bool,
    filter_expr: String,
    /// Why `filter_expr` does not compile; the last text that did is what filters
    /// meanwhile.
    expr_error: Option<crate::filter_expr::ExprError>,
    last_valid_expr: Option<String>,
    exclude_terms: Vec<String>,
    /// Preset last applied to this stream, in memory only: with the filter state edited
    /// since, the presets drop-down shows it as `name *` (see `filter_preset`).
    pub applied_preset: Option<String>,
    pub filter_case_sensitive: bool,
    pub filter_is_regex: bool,
    /// Minimum-level stage of the filter (`Unknown` = off) and its unknown-level toggle.
    pub min_level: LogLevel,
    pub show_unknown_levels: bool,
    /// The bytes of a line the level is looked for in: the stream's override
    /// (`level_bytes=`) when set, else the `level_detect_bytes` setting.
    level_default: usize,
    level_override: Option<usize>,
    /// The override changed: the stream state is saved again (`level_bytes=`).
    pub level_bytes_dirty: bool,
    /// Detected level of every line (`LogLevel as u8`), a prefix of the line index: lines
    /// `>= levels.len()` have not been examined yet. Filled on append, on open for files up
    /// to the job threshold, and by a background `Levels` job for larger ones.
    levels: Vec<u8>,
    /// Effective timestamp of each indexed line in milliseconds since the epoch, with
    /// `NO_TIMESTAMP` for the lines before the first one that carried a time. A line
    /// without a timestamp of its own inherits the previous line's, so a stack trace stays
    /// with the entry it belongs to. Filled lazily: a log is only timed when the time
    /// range or a time jump asks for it.
    timestamps: Vec<i64>,
    /// Format that matched last, tried first on the next line (see `crate::timestamp`).
    timestamp_hint: crate::timestamp::FormatHint,
    /// Lines that carried a timestamp of their own, out of the lines timed so far: the
    /// time controls are pointless on a log whose format we do not read.
    timestamps_parsed: usize,
    /// Set when a timed line goes back in time: go-to-time then scans instead of bisecting.
    timestamps_unordered: bool,
    /// Lines whose timestamp is earlier than the line above's by more than
    /// `out_of_order_tolerance_ms` (a clock jumping back), with the jump in milliseconds
    /// (negative), in line order; at most `MAX_OUT_OF_ORDER`, the others counted.
    out_of_order: Vec<(usize, i64)>,
    out_of_order_more: usize,
    /// 0: no detection.
    out_of_order_tolerance_ms: i64,
    /// Someone needs the whole stream timed (a time window, a time jump) and the
    /// background scan has not finished yet: started, or resumed from the prefix, as soon
    /// as the running job allows it (see `request_timestamps`).
    timestamps_wanted: bool,
    /// Line the time delta column measures from ("Set time anchor here"), instead of the
    /// previous visible row. A line index, so it survives filter changes; dropped with the
    /// selection when the index is rebuilt, and never persisted.
    time_anchor: Option<usize>,
    /// Time window waiting for the cache to be complete; the view keeps what it showed.
    pending_window: Option<PendingWindow>,
    /// Go-to-time input waiting for the cache, and its outcome once resolved, for the
    /// Ctrl+G popup to pick up (`None` inside: the time could not be resolved).
    pending_goto_time: Option<String>,
    goto_time_result: Option<Option<GotoTarget>>,
    /// Lines per level among the cached prefix, indexed by `LogLevel as u8`.
    pub level_counts: [u64; LogLevel::COUNT],
    /// ERROR and FATAL lines per `ERROR_BLOCK_LINES` lines of the cached level prefix,
    /// for the overview strip: block `b` covers lines `b * ERROR_BLOCK_LINES ..`.
    error_blocks: Vec<u32>,
    /// Lines per level over time (see `crate::time_histogram`), fed from the lines that
    /// have both a cached level and a cached timestamp: `0..histogram_len`.
    histogram: TimeHistogram,
    histogram_len: usize,
    /// Line of the next level a running `Timestamps` job sends along with the times
    /// (`None`: it sends none, or the cache moved and the rest is ignored).
    timing_levels_next: Option<usize>,
    /// Bumped whenever the histogram changes; keys the UI caches built over it.
    pub histogram_generation: u64,
    /// Compiled include/exclude filter, shared with filter and search jobs.
    filter: FilterSpec,
    /// The global filter shared by every stream (see `set_global_filter`).
    global_filter: Option<Arc<FilterSpec>>,
    /// "Show in context": the filters suspended around one line (see `enter_context`).
    context: Option<ContextView>,
    /// Collapse of repeated lines (see `collapse`): mode, groups and the row mapping over
    /// them. The groups are formed over the lines the filters leave visible.
    collapse: CollapseState,
    /// The collapse mode changed since it was last persisted.
    pub collapse_mode_dirty: bool,
    /// Line from which the groups must be detected again once the filter result is final
    /// (`Some(0)`: from scratch), and the first line appended while a `Collapse` scan ran,
    /// which that scan does not cover.
    collapse_dirty: Option<usize>,
    collapse_after_job: Option<usize>,
    /// `hidden_bookmark` per group row, and the state it was computed for.
    hidden_bookmark_cache: RefCell<HiddenBookmarkCache>,
    /// Line at the top of the view, set by the viewer every frame, and the row it moved
    /// to when the groups changed under it: the viewer scrolls there, so the content under
    /// the user stays put while a background detection streams groups in.
    pub view_top_line: Option<usize>,
    pub pending_top_row: Option<usize>,
    /// Running background scan, if any (one at a time per stream).
    job: Option<ScanJob>,
    job_generation: u64,
    /// Line index from which the derived state must be refreshed once the job ends.
    pending_refresh_from: Option<usize>,
    /// Full filter / search recomputation requested while another job was running.
    pending_filter: bool,
    pending_search: bool,
    /// True while the line index is being built in the background.
    pub index_pending: bool,
    /// When the current index started, and how long the last full index took (the
    /// stream information).
    pub index_started: Instant,
    pub index_ms: Option<u64>,
    /// Files larger than these run filters/search, or the initial index, on a worker thread.
    pub job_threshold_bytes: u64,
    pub index_job_threshold_bytes: u64,
    pub filtered_lines: Vec<usize>,
    /// Context lines around the matches (the stream bar's `±N`, 0 = off) and the merged
    /// ranges derived from `filtered_lines` for them (see `context_lines`), kept in step
    /// with it by `clear_filtered`, `truncate_filtered` and `extend_filtered`.
    context_lines: u8,
    context_ranges: ContextRanges,
    /// Ranges for a new `N` built on a worker thread (above `BACKGROUND_REBUILD_MATCHES`
    /// matches); the previous ranges stay in use until they arrive.
    context_rebuild: Option<ContextRebuild>,
    /// The ranges were rebuilt in the middle of a filter refresh: the rows, groups and
    /// search follow on the next poll.
    context_rows_stale: bool,
    /// The context lines setting changed since it was last persisted.
    pub context_lines_dirty: bool,
    /// Matches above which a change of `N` rebuilds the ranges on a worker thread
    /// (`BACKGROUND_REBUILD_MATCHES`; lowered by tests).
    pub context_rebuild_threshold: usize,
    /// Bumped whenever `filtered_lines` or the filter behind it may have changed; keys
    /// the UI caches built over the visible rows.
    pub filter_generation: u64,
    pub search_query: String,
    /// How the query is read (text or regex), the case toggle of the regex mode, the
    /// compiled query of the active search, and why the query typed does not compile (the
    /// last valid one keeps its hits).
    pub search_mode: SearchMode,
    pub search_case_sensitive: bool,
    search_matcher: Option<SearchMatcher>,
    pub search_error: Option<String>,
    /// Line hits of the active search in file order, at most `MAX_SEARCH_MATCHES`.
    pub search_matches: Vec<usize>,
    /// Multi-line search: the last line of each listed hit (`search_matches` holds the
    /// first), and the matches too long to report; empty in the other modes.
    pub search_ends: Vec<usize>,
    pub search_skipped: usize,
    /// Every visible line matching the active search, counted past the cap too.
    search_total: usize,
    /// Upper bound on the last line counted in `search_total`, and whether it is that line
    /// exactly. Only read once the list is capped: an append that re-examines lines past
    /// the stored hits needs to know which of the counted-only hits it replaces.
    search_last_counted: usize,
    search_last_counted_exact: bool,
    /// Bumped whenever `search_matches` changes; keys the UI caches built over the hits.
    pub search_generation: u64,
    /// The part of the view the search covers (see `SearchScope`).
    search_scope: SearchScope,
    /// A `Time` scope read on the display clock: `(from, to)` in cache milliseconds,
    /// resolved before each search once the stream is timed.
    scope_time: (Option<i64>, Option<i64>),
    /// The scope went back to the whole view because the file was truncated, rotated or
    /// reloaded; the search box says so until the next scope is set.
    pub search_scope_reset: bool,
    /// A character selection inside one row (`CharSelection`), beside the row selection.
    pub char_selection: Option<CharSelection>,
    /// Selected rows (line indices) for copy/export; `selection_all` marks "every visible row".
    pub selection: BTreeSet<usize>,
    pub selection_all: bool,
    pub selection_anchor: Option<usize>,
    /// Go-to-line box state (per stream): open flag, typed text, last notice.
    pub goto_open: bool,
    pub goto_input: String,
    pub goto_notice: Option<String>,
    /// Short notice shown in the stream bar (e.g. Markdown refused above the size cap).
    pub view_notice: Option<String>,
    /// Bookmarked line indices, the last bookmark jumped to, and a dirty flag for persistence.
    pub bookmarks: BTreeSet<usize>,
    pub bookmark_cursor: Option<usize>,
    /// The out-of-order line the walk stopped at last.
    pub out_of_order_cursor: Option<usize>,
    pub bookmarks_dirty: bool,
    /// Bumped whenever the bookmark set changes (keys the overview strip).
    pub bookmarks_generation: u64,
    /// Notes of manual bookmarks: every key is in `bookmarks` (see `set_bookmark_note`).
    pub bookmark_notes: BTreeMap<usize, String>,
    /// Automatic bookmarks: lines matched by a rule with "Bookmark matching lines",
    /// derived from the rules and never saved; the ones dismissed with CTRL + F2 until
    /// the next reload or rules change; and whether the cap left matches out.
    auto_bookmarks: BTreeSet<usize>,
    dismissed_auto: BTreeSet<usize>,
    auto_bookmarks_capped: bool,
    /// Automatic bookmarks not dismissed, kept up to date so `has_bookmarks` is cheap.
    live_auto: usize,
    /// "Clear bookmarks" covered the lines below this one: a match a running scan (or
    /// one still owed) finds there later arrives dismissed.
    auto_cleared_below: usize,
    /// Matches of lines appended while an `AutoBookmarks` job runs, merged once it ends
    /// so that the cap keeps the first matches in file order.
    auto_appended: Vec<usize>,
    /// Most automatic bookmarks kept (the `auto_bookmark_max` setting): the first ones
    /// in file order.
    pub auto_bookmark_max: usize,
    /// What the flagged rules match on (pattern, regex, case), to tell a change that
    /// moves automatic bookmarks from one that only restyles a rule.
    auto_rules_signature: Vec<(String, bool, bool)>,
    /// A full automatic-bookmark scan is owed (see `run_auto_scan_if_due`), and the lines
    /// the running `AutoBookmarks` job covers: appended lines past it are matched as
    /// they arrive.
    auto_scan_pending: bool,
    auto_scan_end: usize,
    /// The stream bar's bookmark note editor, while it is open.
    pub note_editor: Option<NoteEditor>,
    /// Soft-wrap rows at the viewport width (per stream, persisted in the workspace) and a
    /// dirty flag for persistence.
    pub wrap_lines: bool,
    pub wrap_dirty: bool,
    /// Wrap-mode viewport state, see `wrap_layout`: the anchor row and its hidden pixels,
    /// the approximate offset last handed to the scroll bar, the running average row
    /// height behind that offset, whether the view sits on the last row (follow sticks
    /// only then) and a pending scroll request.
    pub wrap_anchor: WrapAnchor,
    pub wrap_virtual_offset: Option<f32>,
    /// User scrolling measured after the last frame: pixels moved against the offset the
    /// view handed to the scroll area, and the absolute offset it ended on.
    pub wrap_scroll_delta: f32,
    pub wrap_scroll_abs: f32,
    pub wrap_avg_row_height: f32,
    pub wrap_at_bottom: bool,
    pub wrap_request: Option<WrapScroll>,
    /// Background-tab activity: set by the viewer when the stream is drawn, counted by the
    /// engine while it is not; severity 0 = plain lines, 1 = highlight match, 2 = sound alert.
    pub displayed: bool,
    pub unseen_lines: usize,
    pub unseen_severity: u8,
    /// Lines that sounded a highlight rule's alert since the stream opened (the tray badge
    /// counts them while the window is hidden or unfocused).
    pub sound_alerts: u64,
    /// Field parser chosen for the stream (auto by default), what auto detection found,
    /// the number of lines when it ran (it runs again once, when a stream that had fewer
    /// than `fields::DETECT_LINES` reaches them), the parser in use, and why a forced
    /// regex gives none.
    field_choice: ParserChoice,
    field_auto: Option<ParserChoice>,
    field_detected_at: Option<usize>,
    field_parser: Option<Arc<FieldParser>>,
    field_error: Option<String>,
    /// Bumped whenever the parser in use changes; keys the caches of parsed fields.
    pub parser_generation: u64,
    /// The field parser choice or the column view changed and should be persisted.
    pub fields_dirty: bool,
    /// Column view of the fields (a layout of the Text view), the columns chosen in
    /// order (empty: the catalogue's defaults) and their widths in character cells.
    field_view: bool,
    /// The column view was set by the user or by a saved state: a CSV / TSV parser then
    /// leaves it as it is instead of turning it on.
    pub field_view_chosen: bool,
    field_columns: Vec<String>,
    /// The columns pinned at the left of the column view; `None`: the default (the time
    /// column when `pin_time_default`).
    pinned_columns: Option<Vec<String>>,
    /// `pin_time_column` of the settings: the time column is pinned until the user pins.
    pub pin_time_default: bool,
    field_widths: BTreeMap<String, u16>,
    /// Keys seen in the lines (sampled when the parser changes, then from the rows
    /// drawn), whether the sample is still to take, and the parsed rows drawn last.
    field_catalogue: FieldCatalogue,
    field_catalogue_due: bool,
    field_rows: RowCache,
    field_spans: FieldSpans,
    /// Whether the rows were wrapped when `sync_row_mode` last looked (`None` before the
    /// first frame): the column view keeps one row per line even with wrap on.
    rows_wrapped: Option<bool>,
    /// Byte-level hits `(offset, len)` used by the HEX view (text and hex-pattern queries).
    pub search_byte_matches: Vec<(usize, usize)>,
    search_byte_max_len: usize,
    pub current_match_idx: Option<usize>,
    pub last_searched_query: String,
    /// Byte offset the HEX view should scroll to after F3 / Shift+F3.
    pub scroll_to_byte: Option<usize>,
    /// The offset of the first byte the HEX view shows, kept by the interfaces so the
    /// ASM view opens at the same place.
    pub hex_top_offset: u64,
    /// The ASM view (`ViewMode::Asm`): its place and architecture.
    pub asm: crate::disasm::AsmView,
    /// The architecture changed: the stream state is saved again (`disasm_arch=`).
    pub asm_dirty: bool,
    /// When the user last typed in the search box (used to debounce the rescan).
    pub search_edited_at: Option<Instant>,
    /// Bumped every time the buffer / line index is rebuilt; keys derived caches.
    pub buffer_generation: u64,
    /// Bumped when line indices stop meaning the same lines: reload after a truncation,
    /// rotation or rewrite, a re-decode, a pattern switch. Appends leave it alone. Results
    /// kept outside the engine (a search across streams) compare it to know they are stale.
    pub reload_generation: u64,
    /// Line a search across streams asked the view to show (see `request_jump`); the
    /// stream viewer centres it on its next frame, when it knows the row geometry.
    pub pending_jump: Option<usize>,
    /// The lines out of the view by index: those hidden by hand (`user_hidden`) and, in
    /// the column view of a CSV, the lines that continue a quoted record (`record_tails`,
    /// drawn in their record's row). Inclusive line ranges, sorted and merged.
    hidden: Vec<(usize, usize)>,
    /// Lines hidden by hand (`hidden=` per stream), at most `MAX_HIDDEN_RANGES`.
    user_hidden: Vec<(usize, usize)>,
    /// The lines after the first of each CSV record whose quoted cell runs over several
    /// lines, found by `scan_records` up to `record_scan_next`; `record_open` is the first
    /// line of a record still open there.
    record_tails: Vec<(usize, usize)>,
    record_scan_next: usize,
    record_open: Option<usize>,
    /// The hidden ranges changed: the stream state is saved again (`hidden=`).
    pub hidden_dirty: bool,
    /// A reload cleared the hidden ranges: the interfaces say so once (`hidden_cleared`).
    pub hidden_cleared: bool,
    /// A line the stream was opened at (`app.log:1204`, 0-based) that the index has not
    /// reached yet, with the language of the notice when it is past the end.
    pending_open_line: Option<(usize, crate::i18n::Language)>,
    /// Token picked by a double-click (selection highlight): every exact occurrence in the
    /// drawn rows is outlined. Never persisted; cleared by a reload.
    selection_token: Option<String>,
    /// Highlight rule `F4` / `SHIFT + F4` walk to (index into the rules), forgotten when
    /// the rules change.
    rule_cursor: Option<usize>,
    /// A rule walk still going on (see `step_rule_seek`).
    rule_seek: Option<RuleSeek>,
    /// How the rows show their leading timestamp, and what a timestamp without a zone
    /// means (per stream, saved as `time_display` / `time_source_zone`).
    time_display: crate::timestamp::TimeDisplay,
    time_source_zone: crate::timestamp::SourceZone,
    /// The clock the stream's log format says the log writes (`timestamp_zone`): what a
    /// timestamp means while the stream's own zone is local. Never saved.
    format_zone: Option<crate::timestamp::SourceZone>,
    /// Zone the stream's timestamps state (sampled from its first timed lines) and the
    /// reload generation it was read at: what the time controls convert with.
    time_zone_sample: Option<(u64, Option<i32>, crate::timestamp::FormatHint)>,
    /// The stream bar's "search all streams" button was pressed: the app opens the Find
    /// results tab with this stream's query after the dock is drawn.
    pub find_all_request: bool,
    /// "Go to the logging statement" asked for this line (the app looks it up).
    pub log_statement_request: Option<usize>,
    /// The stream menu asked for a bookmark report of this stream: the app opens the
    /// report dialog after the dock is drawn.
    pub report_request: bool,
    /// The selected rows (or the current hit) go to the scratchpad; `true` with a
    /// reference line above them. Applied by the app after the dock is drawn.
    pub scratch_request: Option<bool>,
    /// A derived stream ("Open filter as new tab") feeds its spool from its source.
    pub derived: Option<Box<crate::filter_tab::DerivedFeeder>>,
    /// A merged view feeds its spool from its sources, interleaved by timestamp.
    pub merged: Option<Box<crate::merged_stream::MergedFeeder>>,
    /// The stream menu asked for a merged view starting with this stream (applied by the
    /// app, which opens its dialog).
    pub merged_request: bool,
    /// "Split file..." in the stream menu (applied by the app, which opens its dialog).
    pub split_request: bool,
    /// An export item of the stream menu (applied by the app, which opens its dialog).
    pub export_request: Option<crate::export::Scope>,
    /// "Create format from these lines" on this row (applied by the app, which opens the
    /// Log formats dialog with the row, or the selection holding it).
    pub format_request: Option<usize>,
    /// The stream menu asked for its filter as a new tab (applied by the app).
    pub filter_tab_request: bool,
    /// The Statistics tab was asked for: of this field, or of the stream (`None`).
    pub stats_request: Option<Option<String>>,
    /// The Operations tab was asked for: by this field, or of the stream (`None`).
    pub ops_request: Option<Option<String>>,
    /// The row menu asked for a compare (applied by the app).
    pub compare_request: Option<crate::compare::CompareRequest>,
    /// "Show in context" on a derived stream: the source line to show in the source.
    pub source_context_request: Option<usize>,
    /// Markdown-mode text (HTML converted when needed), cached per buffer generation.
    pub markdown_text_cache: Option<(u64, String)>,
    pub highlight_rules: Vec<HighlightRule>,
    compiled_highlights: Vec<CompiledHighlight>,
    /// Quick labels (see `QuickLabel`) with their lower-cased text, evaluated after the
    /// user rules by `match_highlight_spans`.
    quick_labels: Vec<(QuickLabel, String)>,
    /// The quick labels the app set (`set_quick_labels`): `quick_labels` adds the kept
    /// searches to them.
    global_labels: Vec<QuickLabel>,
    /// The stream's kept searches (see `crate::named_search`).
    pub named: crate::named_search::NamedSearches,
    /// Copy as excerpt's flavour, from the settings (`excerpt_format`).
    pub excerpt_flavour: crate::export::ExcerptFlavour,
    /// Kinds of the automatic highlighting, `NONE` while it is off (`set_auto_tokens`).
    auto_tokens: TokenKinds,
    pub expanded_json_lines: HashSet<usize>,
    /// The open nodes of each expanded JSON row's tree (`json_tree`); a row without an
    /// entry shows its first level.
    pub json_open: HashMap<usize, HashSet<usize>>,
    /// The trees of the expanded JSON rows, read once (see `json_tree`).
    json_trees: RefCell<HashMap<usize, Arc<JsonTreeResult>>>,
    pub requested_scroll_x: Option<f32>,
    pub requested_scroll_y: Option<f32>,
    pub scroll_to_line: Option<usize>,
    pub markdown_max_bytes: u64,
    pub current_scroll_x: f32,
    pub current_scroll_y: f32,
    pub max_line_bytes: usize,
    pub max_detected_width: f32,
    pub last_sound_alert_time: Instant,
    /// Sounds the engine asked for and the front end has not played yet (see
    /// `take_sounds`).
    pending_sounds: Vec<SoundAlertPreset>,
    /// Patterns of the highlight rules that have an external tool bound to them; set by
    /// the app from the tools list. Matches on appended lines are queued in
    /// `pending_tool_hits` as `(rule pattern, line index)` for the app to run, capped at
    /// `MAX_PENDING_TOOL_HITS` per poll (the runner throttles anyway).
    pub tool_bound_rules: HashSet<String>,
    pub pending_tool_hits: Vec<(String, usize)>,
    /// Appended lines matched by a rule with "Notify", for the app to notify (at most
    /// `MAX_PENDING_NOTIFY_HITS`; beyond, only `notify_overflow` counts them).
    pub pending_notify_hits: Vec<crate::notifications::Hit>,
    pub notify_overflow: u64,
    _watcher: Option<RecommendedWatcher>,
    rx: Receiver<notify::Result<Event>>,
    pub last_read_time: Instant,
    pub bytes_read_since_tick: u64,
    pub throughput_bps: f64,
    /// The stream opened on an empty file: its encoding and binary detection had no
    /// sample and run again once it holds `ENCODING_SAMPLE_BYTES` (or, for a compressed
    /// stream, when the decompression ends with fewer).
    pub encoding_pending: bool,
    /// ANSI escape handling chosen for the stream (`Auto` unless the user picked a mode),
    /// a dirty flag for persistence, whether auto-detection has seen an SGR sequence, and
    /// when auto mode switched to render on appended data (for the stream bar notice).
    pub ansi_mode: AnsiMode,
    pub ansi_dirty: bool,
    /// The timeline histogram is shown above this stream's rows, and a dirty flag for
    /// persistence (it is kept per stream, like the ANSI mode).
    pub timeline_open: bool,
    pub timeline_dirty: bool,
    /// The line-number and time delta columns of this stream (stream bar `# 123` and
    /// `Δt`). A new stream starts from the `[general]` defaults, which the app applies;
    /// the dirty flag asks it to save the stream's own values.
    pub show_line_numbers: bool,
    pub show_time_delta: bool,
    pub view_columns_dirty: bool,
    ansi_detected: bool,
    pub ansi_switched_at: Option<Instant>,
    /// Auto-detection samples the head of what the stream held when it was read from the
    /// start (bytes before this offset); every byte appended after it is examined.
    ansi_head_end: u64,
    /// Decompression job and spool of a stream read from a gzip file or a zip entry
    /// (see `compressed`); `path` is then the archive (or `archive/entry`) and
    /// `current_file` the spool. Declared last so the file handle above is closed before
    /// the spool is deleted.
    pub compressed: Option<crate::compressed::CompressedStream>,
    /// Copier and spool of the standard-input stream (see `stdin_source`); `path` is
    /// then `<stdin>` and `current_file` the spool. Last for the same reason.
    pub stdin: Option<crate::stdin_source::StdinStream>,
    /// Child process, copier and spool of a system source (see `system_source`); `path`
    /// is then its URI and `current_file` the spool. Last for the same reason.
    pub system: Option<crate::system_source::SystemStream>,
    /// Client, copier and spool of a remote file over SSH (see `ssh_source`); `path` is
    /// then its URL and `current_file` the spool. Last for the same reason.
    pub ssh: Option<crate::ssh_source::SshStream>,
    /// Sockets, copier and spool of a listener stream (see `net_listener`); `path` is
    /// then its URL and `current_file` the spool. Last for the same reason.
    pub listener: Option<crate::net_listener::ListenerStream>,
    /// The capture of a Windows debug-output stream (see `debug_output`).
    pub debug_output: Option<crate::debug_output::DebugStream>,
    /// The producer, copier and spool of a file read with its rotations (see `rotation`);
    /// `path` is then `rotated:<file>` and `current_file` the spool.
    pub rotation: Option<crate::rotation::RotationStream>,
    /// The copier of a clipboard stream (see `clipboard_source`); `path` is then
    /// `<clipboard N>`.
    pub clipboard: Option<crate::clipboard_source::ClipboardStream>,
    /// The rotations the stream bar offers to include: how many and their bytes.
    pub rotation_offer: Option<(usize, u64)>,
    /// The stream bar's Include rotations was clicked (applied by the front end).
    pub rotation_request: bool,
    /// A source location the row menu or a Ctrl + click asked to open (applied by the
    /// front end, which has the editor command and the source roots).
    pub source_request: Option<(crate::source_links::Location, crate::source_links::Target)>,
    /// Program, copier and spool of a source plugin stream (see `plugin_source`); `path`
    /// is then its URI without the secrets and `current_file` the spool.
    pub plugin: Option<crate::plugin_source::PluginStream>,
    /// The worker of a Windows Event Log stream (see `eventlog`).
    pub event_log: Option<crate::eventlog::EventLogStream>,
    /// The copier of a DLT file read as text (see `dlt`); `path` is then the `.dlt` file
    /// and `current_file` the spool.
    pub dlt: Option<crate::dlt::DltStream>,
    /// The Statistics tab of the stream, while it is open (see `open_stats`).
    pub stats: Option<crate::field_stats::StatsState>,
    /// The Operations tab of the stream, while it is open (see `open_operations`).
    pub operations: Option<crate::operations::OpsState>,
    /// The Query tab of the stream: its last query, run or result (see `run_query`).
    pub query: Option<QueryState>,
    /// The Query tab was asked for (stream menu, palette).
    pub query_request: bool,
    /// A row of a query result was double-clicked: show this line (applied by the app).
    pub query_jump: Option<usize>,
    /// The Patterns tab of the stream, while it is open (see `open_patterns`).
    pub patterns: Option<crate::patterns::PatternState>,
    /// The Patterns tab was asked for (stream menu, `CTRL + SHIFT + G`).
    pub patterns_request: bool,
    /// The pattern filter (see `set_pattern_filter`), part of `filter`.
    pattern_filter: Option<Arc<crate::patterns::PatternFilter>>,
    /// What the patterns were learnt over (`pattern_scope_key`): a view change that keeps
    /// it (the pattern filter itself, a deferred refresh of it) learns nothing again.
    pattern_scope: Option<u64>,
    /// The pattern filter was cleared because the patterns were learnt again.
    pub pattern_filter_dropped: bool,
    /// The Explain tab of the stream (see `explain_span`).
    pub explain: Option<crate::spike::ExplainState>,
    /// A span to explain, asked by the histogram or the time range popup (applied by the
    /// app, which opens the tab).
    pub explain_request: Option<(i64, i64)>,
    /// Numeric fields plotted over the timeline (see `set_plots`), saved as `plot=`.
    plots: Vec<crate::plot::PlotSpec>,
    /// Their series, while any is plotted.
    pub plot: Option<crate::plot::PlotState>,
}

/// Directory scan cadence of a pattern stream.
pub const PATTERN_SCAN_INTERVAL: Duration = Duration::from_secs(2);
/// How many `pattern_scan_interval`s apart the full walks of a recursive pattern stream
/// are (10 s): its watcher asks for a scan as soon as a file appears.
pub const RECURSIVE_SCAN_FACTOR: u32 = 5;
/// Minimum cadence between fallback size checks via filesystem metadata (500 ms).
pub const SIZE_CHECK_INTERVAL: Duration = Duration::from_millis(500);
pub const SWITCH_NOTICE_DURATION: Duration = Duration::from_secs(5);

/// Callback fired from the filesystem watcher thread as soon as an event arrives, used
/// by the app to wake the event loop so an idle software-rendered window still picks up
/// new lines without a periodic repaint.
pub type WakeFn = Arc<dyn Fn() + Send + Sync>;

impl TailEngine {
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self, std::io::Error> {
        Self::open_with_thresholds(path, JOB_THRESHOLD_BYTES, INDEX_JOB_THRESHOLD_BYTES)
    }

    /// Like `open`, with a callback invoked from the filesystem watcher thread as soon as
    /// an event arrives (used by the app to wake an idle event loop without repainting).
    pub fn open_with_wake<P: AsRef<Path>>(path: P, wake: WakeFn) -> Result<Self, std::io::Error> {
        Self::open_impl(
            path,
            JOB_THRESHOLD_BYTES,
            INDEX_JOB_THRESHOLD_BYTES,
            Some(wake),
        )
    }

    /// Like `open`, with explicit sizes above which filters/search and the initial index
    /// run on a worker thread (tests use 0 to exercise the background paths on small files).
    pub fn open_with_thresholds<P: AsRef<Path>>(
        path: P,
        job_threshold_bytes: u64,
        index_job_threshold_bytes: u64,
    ) -> Result<Self, std::io::Error> {
        Self::open_impl(path, job_threshold_bytes, index_job_threshold_bytes, None)
    }

    fn open_impl<P: AsRef<Path>>(
        path: P,
        job_threshold_bytes: u64,
        index_job_threshold_bytes: u64,
        wake: Option<WakeFn>,
    ) -> Result<Self, std::io::Error> {
        let path_buf = path.as_ref().to_path_buf();
        let metadata = std::fs::metadata(&path_buf)?;
        // Security check: ensure target path is a regular file.
        // Prevents opening directories, device nodes (/dev/zero, /dev/urandom),
        // FIFOs/named pipes, or sockets that cause hanging or infinite memory allocation (DoS).
        if !metadata.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Target path is not a regular file",
            ));
        }
        let file_size = metadata.len();
        let last_modified = metadata.modified().ok();

        let source = FileSource::open(&path_buf)?;
        let sample = source.read_to_vec(0, 512);
        let (detected_encoding, is_binary) = Self::detect_encoding(&sample);
        let view_mode =
            Self::initial_view_mode(&path_buf, is_binary, file_size, MARKDOWN_MAX_BYTES);

        let (tx, rx) = channel();
        let mut watcher = Self::watcher_with_wake(wake, tx);
        if let Some(ref mut w) = watcher {
            let _ = w.watch(&path_buf, RecursiveMode::NonRecursive);
        }

        let current_file = Some(path_buf.clone());
        let opened_empty = file_size == 0;
        let mut engine = Self::assemble(
            path_buf,
            source,
            file_size,
            last_modified,
            detected_encoding,
            view_mode,
            watcher,
            rx,
            job_threshold_bytes,
            index_job_threshold_bytes,
        );
        engine.current_file = current_file;
        engine.encoding_pending = opened_empty;
        Ok(engine)
    }

    /// Opens a pattern stream: `dir/glob` where `glob` holds `*` / `?` wildcards. The
    /// stream tails the newest matching file and switches when a newer one appears; while
    /// nothing matches it is empty and picks up the first file that does.
    pub fn open_pattern<P: AsRef<Path>>(pattern_path: P) -> Result<Self, std::io::Error> {
        Self::open_pattern_with_thresholds(
            pattern_path,
            JOB_THRESHOLD_BYTES,
            INDEX_JOB_THRESHOLD_BYTES,
        )
    }

    /// Like `open_pattern`, with a filesystem-watcher wake callback (see `open_with_wake`).
    pub fn open_pattern_with_wake<P: AsRef<Path>>(
        pattern_path: P,
        wake: WakeFn,
    ) -> Result<Self, std::io::Error> {
        Self::open_pattern_impl(
            pattern_path,
            JOB_THRESHOLD_BYTES,
            INDEX_JOB_THRESHOLD_BYTES,
            Some(wake),
        )
    }

    /// Like `open_pattern`, with explicit background-job thresholds (see `open_with_thresholds`).
    pub fn open_pattern_with_thresholds<P: AsRef<Path>>(
        pattern_path: P,
        job_threshold_bytes: u64,
        index_job_threshold_bytes: u64,
    ) -> Result<Self, std::io::Error> {
        Self::open_pattern_impl(
            pattern_path,
            job_threshold_bytes,
            index_job_threshold_bytes,
            None,
        )
    }

    fn open_pattern_impl<P: AsRef<Path>>(
        pattern_path: P,
        job_threshold_bytes: u64,
        index_job_threshold_bytes: u64,
        wake: Option<WakeFn>,
    ) -> Result<Self, std::io::Error> {
        let Some(spec) = FolderSpec::parse(pattern_path.as_ref()) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Not a file-name pattern",
            ));
        };
        if !spec.dir.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "Pattern directory does not exist",
            ));
        }
        let pattern_path = pattern_path.as_ref().to_path_buf();

        let (tx, rx) = channel();
        let mut watcher = Self::watcher_with_wake(wake, tx);
        if let Some(ref mut w) = watcher {
            // The folder itself only, also with subfolders: a recursive watch walks the
            // whole tree, links included, before it returns. Deeper files are found by
            // the timed walk.
            let _ = w.watch(&spec.dir, RecursiveMode::NonRecursive);
        }

        let mut engine = Self::assemble(
            pattern_path,
            FileSource::empty(),
            0,
            None,
            FileEncoding::Utf8,
            ViewMode::Text,
            watcher,
            rx,
            job_threshold_bytes,
            index_job_threshold_bytes,
        );
        engine.pattern = Some(spec.patterns_text());
        let newest = spec.newest();
        engine.folder = Some(spec);
        if let Some(newest) = newest {
            engine.switch_to(newest)?;
            engine.switch_notice = None;
        }
        Ok(engine)
    }

    /// Builds a filesystem watcher that forwards events to the channel and, when `wake`
    /// is set, calls it from the watcher thread as soon as an event arrives.
    fn watcher_with_wake(
        wake: Option<WakeFn>,
        tx: std::sync::mpsc::Sender<notify::Result<Event>>,
    ) -> Option<RecommendedWatcher> {
        match wake {
            Some(wake) => RecommendedWatcher::new(
                move |res: notify::Result<Event>| {
                    let _ = tx.send(res);
                    wake();
                },
                notify::Config::default(),
            )
            .ok(),
            None => RecommendedWatcher::new(tx, notify::Config::default()).ok(),
        }
    }

    /// True for a stream opened from a file-name pattern.
    pub fn is_pattern(&self) -> bool {
        self.pattern.is_some()
    }

    /// Name of the file currently tailed (the resolved file of a pattern stream), if any.
    pub fn current_file_name(&self) -> Option<String> {
        self.current_file
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().to_string())
    }

    /// The switch notice while it is younger than 5 seconds.
    pub fn active_switch_notice(&self) -> Option<&str> {
        match &self.switch_notice {
            Some((name, at)) if at.elapsed() < SWITCH_NOTICE_DURATION => Some(name.as_str()),
            _ => None,
        }
    }

    /// Rescans the pattern directory and switches to the newest match when it differs
    /// from the file being tailed. Returns true when a switch happened.
    pub fn rescan_pattern(&mut self) -> bool {
        self.last_pattern_scan = Instant::now();
        self.folder_dirty = false;
        let Some(newest) = self.folder.as_ref().and_then(FolderSpec::newest) else {
            // Nothing matches (any more): keep the current file, if there is one.
            return false;
        };
        if self.current_file.as_ref() == Some(&newest) {
            return false;
        }
        self.switch_to(newest).is_ok()
    }

    /// Binds the stream to another file. Filters, highlight rules, search query, wrap and
    /// encoding are kept; the buffer, line index, per-line caches, bookmarks, selection and
    /// unseen counters start over. No sound is played.
    pub fn switch_to(&mut self, path: PathBuf) -> Result<(), std::io::Error> {
        let metadata = std::fs::metadata(&path)?;
        if !metadata.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Target path is not a regular file",
            ));
        }
        let source = FileSource::open(&path)?;
        if self.current_file.is_none() {
            // First file of an empty pattern stream: nothing was detected yet.
            let sample = source.read_to_vec(0, 512);
            let (encoding, is_binary) = Self::detect_encoding(&sample);
            self.encoding = encoding;
            if is_binary {
                self.view_mode = ViewMode::Hex;
            }
        }
        if self.view_mode == ViewMode::Markdown && metadata.len() > self.markdown_max_bytes {
            self.view_mode = ViewMode::Text;
        }
        self.file_size = metadata.len();
        self.last_modified = metadata.modified().ok();
        self.source = source;
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        self.current_file = Some(path);

        self.max_line_bytes = 0;
        self.max_detected_width = 0.0;
        self.expanded_json_lines.clear();
        self.json_open.clear();
        self.json_trees.get_mut().clear();
        self.markdown_text_cache = None;
        self.unseen_lines = 0;
        self.unseen_severity = 0;
        self.has_new_data = true;
        self.scroll_to_line = None;
        self.requested_scroll_x = None;
        self.requested_scroll_y = None;
        self.current_scroll_y = 0.0;
        self.wrap_dirty = true;
        self.wrap_anchor = WrapAnchor::TOP;
        self.wrap_virtual_offset = None;
        self.wrap_request = None;
        self.wrap_at_bottom = true;
        self.bytes_read_since_tick = 0;
        self.ansi_head_end = self.source.len();
        // Drops selection, bookmarks, jobs and per-line caches; re-applies filters and search.
        self.rebuild_line_index();
        self.update_fingerprints();
        self.switch_notice = Some((name, Instant::now()));
        Ok(())
    }

    /// Runs the encoding and binary detection again on the first bytes of the file; a
    /// binary file switches to the HEX view (the Markdown view was already chosen from
    /// the name when the file was opened).
    fn redetect_encoding(&mut self) {
        let sample = self.source.read_to_vec(0, ENCODING_SAMPLE_BYTES as usize);
        let (encoding, is_binary) = Self::detect_encoding(&sample);
        self.encoding = encoding;
        if is_binary {
            self.view_mode = ViewMode::Hex;
        }
    }

    /// Settles a detection still pending on a stream that will not grow any more (a
    /// finished decompression under the sample size), rebuilding the index when the
    /// encoding changes.
    pub fn finish_encoding_detection(&mut self) {
        if !self.encoding_pending {
            return;
        }
        self.encoding_pending = false;
        if self.file_size == 0 {
            return;
        }
        let before = (self.encoding, self.view_mode);
        self.redetect_encoding();
        if (self.encoding, self.view_mode) != before {
            self.rebuild_line_index();
        }
    }

    /// Encoding detection on the first bytes of a file: BOMs, UTF-16 without BOM, and a
    /// NUL byte marking a binary file (shown in HEX).
    pub fn detect_encoding(sample: &[u8]) -> (FileEncoding, bool) {
        if sample.is_empty() {
            return (FileEncoding::Utf8, false);
        }
        if sample.starts_with(&[0xEF, 0xBB, 0xBF]) {
            (FileEncoding::Utf8, false)
        } else if sample.starts_with(&[0xFF, 0xFE]) {
            (FileEncoding::UnicodeLe, false)
        } else if sample.starts_with(&[0xFE, 0xFF]) {
            (FileEncoding::UnicodeBe, false)
        } else if sample.len() >= 4
            && sample.iter().step_by(2).all(|&b| b != 0)
            && sample.iter().skip(1).step_by(2).all(|&b| b == 0)
        {
            (FileEncoding::UnicodeLe, false)
        } else if sample.len() >= 4
            && sample.iter().step_by(2).all(|&b| b == 0)
            && sample.iter().skip(1).step_by(2).all(|&b| b != 0)
        {
            (FileEncoding::UnicodeBe, false)
        } else if sample.contains(&0) {
            (FileEncoding::Utf8, true)
        } else {
            (FileEncoding::Utf8, false)
        }
    }

    fn initial_view_mode(
        path: &Path,
        is_binary: bool,
        file_size: u64,
        max_markdown_bytes: u64,
    ) -> ViewMode {
        let is_markdown = path
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| s.eq_ignore_ascii_case("md") || s.eq_ignore_ascii_case("markdown"))
            .unwrap_or(false);
        if is_binary {
            ViewMode::Hex
        } else if is_markdown && file_size <= max_markdown_bytes {
            ViewMode::Markdown
        } else {
            ViewMode::Text
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn assemble(
        path_buf: PathBuf,
        source: FileSource,
        file_size: u64,
        last_modified: Option<std::time::SystemTime>,
        detected_encoding: FileEncoding,
        view_mode: ViewMode,
        watcher: Option<RecommendedWatcher>,
        rx: Receiver<notify::Result<Event>>,
        job_threshold_bytes: u64,
        index_job_threshold_bytes: u64,
    ) -> Self {
        let mut engine = Self {
            path: path_buf,
            pattern: None,
            folder: None,
            folder_dirty: false,
            current_file: None,
            file_removed: false,
            pattern_scan_interval: PATTERN_SCAN_INTERVAL,
            last_pattern_scan: Instant::now(),
            size_check_interval: Duration::ZERO,
            last_size_check: Instant::now()
                .checked_sub(Duration::from_secs(1))
                .unwrap_or_else(Instant::now),
            switch_notice: None,
            source,
            head_fingerprint: Vec::new(),
            tail_fingerprint: (0, Vec::new()),
            line_offsets: Vec::new(),
            file_size,
            last_modified,
            follow_tail: true,
            char_selection: None,
            selection: BTreeSet::new(),
            selection_all: false,
            selection_anchor: None,
            goto_open: false,
            goto_input: String::new(),
            goto_notice: None,
            view_notice: None,
            bookmarks: BTreeSet::new(),
            bookmark_cursor: None,
            out_of_order_cursor: None,
            bookmarks_dirty: false,
            bookmarks_generation: 0,
            bookmark_notes: BTreeMap::new(),
            auto_bookmarks: BTreeSet::new(),
            dismissed_auto: BTreeSet::new(),
            auto_bookmarks_capped: false,
            live_auto: 0,
            auto_cleared_below: 0,
            auto_appended: Vec::new(),
            auto_bookmark_max: DEFAULT_AUTO_BOOKMARK_MAX,
            auto_rules_signature: Vec::new(),
            auto_scan_pending: false,
            auto_scan_end: 0,
            note_editor: None,
            wrap_lines: false,
            wrap_dirty: false,
            wrap_anchor: WrapAnchor::TOP,
            wrap_virtual_offset: None,
            wrap_scroll_delta: 0.0,
            wrap_scroll_abs: 0.0,
            wrap_avg_row_height: 0.0,
            wrap_at_bottom: true,
            wrap_request: None,
            displayed: false,
            unseen_lines: 0,
            unseen_severity: 0,
            is_watching: true,
            has_new_data: false,
            view_mode,
            hex_columns: 16,
            size_unit: SizeUnit::Bytes,
            encoding: detected_encoding,
            include_terms: Vec::new(),
            filter_expr_mode: false,
            filter_expr: String::new(),
            expr_error: None,
            last_valid_expr: None,
            exclude_terms: Vec::new(),
            applied_preset: None,
            filter_case_sensitive: false,
            filter_is_regex: false,
            time_from: None,
            time_to: None,
            time_from_text: String::new(),
            time_to_text: String::new(),
            time_range_error: false,
            live_checked_at: Instant::now(),
            live_refiltered_at: None,
            min_level: LogLevel::Unknown,
            show_unknown_levels: false,
            level_default: crate::log_level::DEFAULT_WINDOW,
            level_override: None,
            level_bytes_dirty: false,
            levels: Vec::new(),
            timestamps: Vec::new(),
            timestamp_hint: crate::timestamp::FormatHint::default(),
            timestamps_parsed: 0,
            timestamps_unordered: false,
            out_of_order: Vec::new(),
            out_of_order_more: 0,
            out_of_order_tolerance_ms: DEFAULT_OUT_OF_ORDER_TOLERANCE_MS,
            timestamps_wanted: false,
            time_anchor: None,
            pending_window: None,
            pending_goto_time: None,
            goto_time_result: None,
            level_counts: [0; LogLevel::COUNT],
            error_blocks: Vec::new(),
            histogram: TimeHistogram::default(),
            histogram_len: 0,
            timing_levels_next: None,
            histogram_generation: 0,
            filter: FilterSpec::default(),
            global_filter: None,
            context: None,
            collapse: CollapseState::default(),
            collapse_mode_dirty: false,
            collapse_dirty: None,
            collapse_after_job: None,
            hidden_bookmark_cache: RefCell::default(),
            view_top_line: None,
            pending_top_row: None,
            job: None,
            job_generation: 0,
            pending_refresh_from: None,
            pending_filter: false,
            pending_search: false,
            index_pending: false,
            index_started: Instant::now(),
            index_ms: None,
            job_threshold_bytes,
            index_job_threshold_bytes,
            filtered_lines: Vec::new(),
            context_lines: 0,
            context_ranges: ContextRanges::default(),
            context_rebuild: None,
            context_rows_stale: false,
            context_lines_dirty: false,
            context_rebuild_threshold: BACKGROUND_REBUILD_MATCHES,
            filter_generation: 0,
            search_query: String::new(),
            search_mode: SearchMode::Text,
            search_case_sensitive: false,
            search_matcher: None,
            search_error: None,
            search_ends: Vec::new(),
            search_skipped: 0,
            search_matches: Vec::new(),
            search_total: 0,
            search_last_counted: 0,
            search_last_counted_exact: false,
            search_generation: 0,
            search_scope: SearchScope::All,
            scope_time: (None, None),
            search_scope_reset: false,
            search_byte_matches: Vec::new(),
            search_byte_max_len: 0,
            current_match_idx: None,
            last_searched_query: String::new(),
            scroll_to_byte: None,
            hex_top_offset: 0,
            asm: crate::disasm::AsmView::default(),
            asm_dirty: false,
            search_edited_at: None,
            buffer_generation: 0,
            reload_generation: 0,
            pending_jump: None,
            hidden: Vec::new(),
            user_hidden: Vec::new(),
            record_tails: Vec::new(),
            record_scan_next: 0,
            record_open: None,
            hidden_dirty: false,
            hidden_cleared: false,
            pending_open_line: None,
            selection_token: None,
            rule_cursor: None,
            rule_seek: None,
            time_display: crate::timestamp::TimeDisplay::Written,
            time_source_zone: crate::timestamp::SourceZone::Local,
            format_zone: None,
            time_zone_sample: None,
            find_all_request: false,
            log_statement_request: None,
            report_request: false,
            sound_alerts: 0,
            field_choice: ParserChoice::Auto,
            field_auto: None,
            field_detected_at: None,
            field_parser: None,
            field_error: None,
            parser_generation: 0,
            fields_dirty: false,
            field_view: false,
            field_view_chosen: false,
            field_columns: Vec::new(),
            pinned_columns: None,
            pin_time_default: true,
            field_widths: BTreeMap::new(),
            field_catalogue: FieldCatalogue::default(),
            field_catalogue_due: false,
            field_rows: RowCache::default(),
            field_spans: FieldSpans::new(),
            rows_wrapped: None,
            scratch_request: None,
            derived: None,
            merged: None,
            merged_request: false,
            split_request: false,
            export_request: None,
            format_request: None,
            filter_tab_request: false,
            stats_request: None,
            ops_request: None,
            compare_request: None,
            source_context_request: None,
            markdown_text_cache: None,
            highlight_rules: Vec::new(),
            compiled_highlights: Vec::new(),
            quick_labels: Vec::new(),
            global_labels: Vec::new(),
            named: crate::named_search::NamedSearches::default(),
            excerpt_flavour: crate::export::ExcerptFlavour::default(),
            auto_tokens: TokenKinds::NONE,
            expanded_json_lines: HashSet::new(),
            json_open: HashMap::new(),
            json_trees: RefCell::new(HashMap::new()),
            requested_scroll_x: None,
            requested_scroll_y: None,
            scroll_to_line: None,
            markdown_max_bytes: MARKDOWN_MAX_BYTES,
            current_scroll_x: 0.0,
            current_scroll_y: 0.0,
            max_line_bytes: 0,
            max_detected_width: 0.0,
            last_sound_alert_time: Instant::now(),
            pending_sounds: Vec::new(),
            tool_bound_rules: HashSet::new(),
            pending_tool_hits: Vec::new(),
            pending_notify_hits: Vec::new(),
            notify_overflow: 0,
            _watcher: watcher,
            rx,
            last_read_time: Instant::now(),
            bytes_read_since_tick: 0,
            throughput_bps: 0.0,
            encoding_pending: false,
            compressed: None,
            stdin: None,
            system: None,
            ssh: None,
            listener: None,
            debug_output: None,
            source_request: None,
            rotation: None,
            clipboard: None,
            rotation_offer: None,
            rotation_request: false,
            plugin: None,
            event_log: None,
            dlt: None,
            stats: None,
            operations: None,
            query: None,
            query_request: false,
            query_jump: None,
            patterns: None,
            patterns_request: false,
            pattern_filter: None,
            pattern_scope: None,
            pattern_filter_dropped: false,
            explain: None,
            explain_request: None,
            plots: Vec::new(),
            plot: None,
            ansi_mode: AnsiMode::Auto,
            ansi_dirty: false,
            timeline_open: false,
            timeline_dirty: false,
            show_line_numbers: true,
            show_time_delta: false,
            view_columns_dirty: false,
            ansi_detected: false,
            ansi_switched_at: None,
            ansi_head_end: 0,
        };

        engine.ansi_head_end = engine.source.len();
        engine.rebuild_line_index();
        engine.update_fingerprints();
        engine
    }

    /// Raw bytes `[offset, offset + len)` for the HEX view, read through the block cache.
    pub fn get_bytes(&self, offset: usize, len: usize) -> Option<Vec<u8>> {
        if offset as u64 >= self.source.len() {
            return None;
        }
        Some(self.source.read_to_vec(offset as u64, len))
    }

    pub fn total_hex_rows(&self, bytes_per_row: usize) -> usize {
        if bytes_per_row == 0 || self.file_size == 0 {
            return 0;
        }
        (self.file_size as usize).div_ceil(bytes_per_row)
    }

    pub fn next_size_unit(&mut self) {
        self.size_unit = match self.size_unit {
            SizeUnit::Bytes => SizeUnit::MB,
            SizeUnit::MB => SizeUnit::GB,
            SizeUnit::GB => SizeUnit::Hex,
            SizeUnit::Hex => SizeUnit::Bytes,
        };
    }

    pub fn format_size(&self) -> String {
        match self.size_unit {
            SizeUnit::Bytes => format!("{} B", self.file_size),
            SizeUnit::MB => format!("{:.2} MB", self.file_size as f64 / (1024.0 * 1024.0)),
            SizeUnit::GB => format!(
                "{:.3} GB",
                self.file_size as f64 / (1024.0 * 1024.0 * 1024.0)
            ),
            SizeUnit::Hex => format!("0x{:X}", self.file_size),
        }
    }

    pub fn set_highlight_rules(&mut self, rules: Vec<HighlightRule>) {
        if rules != self.highlight_rules {
            self.rule_cursor = None;
            self.rule_seek = None;
        }
        self.compiled_highlights = rules.iter().map(CompiledHighlight::compile).collect();
        self.highlight_rules = rules;
        self.recompute_filtered_lines();
        // Only a change of what bookmarks lines recomputes them (and forgets dismissals):
        // colours, styles and sounds leave them alone.
        let signature = self.auto_rule_signature();
        if signature != self.auto_rules_signature {
            self.auto_rules_signature = signature;
            self.dismissed_auto.clear();
            self.auto_cleared_below = 0;
            self.recompute_auto_bookmarks();
        }
    }

    pub fn refresh_filters(&mut self) {
        // A filter change ends the context view: the new filter applies, and the line
        // shown in context stays centred when it is still visible.
        let anchor = self.context.take().map(|c| c.line);
        self.filter = self.build_filter();
        self.recompute_filtered_lines();
        // A character selection goes with its line when the new filter hides it.
        if self
            .char_selection
            .as_ref()
            .is_some_and(|sel| !self.is_line_visible(sel.line))
        {
            self.char_selection = None;
        }
        if let Some(line) = anchor {
            if self.get_visible_row_of_line(line).is_some() {
                self.pending_jump = Some(line);
            }
        }
    }

    /// Whether the rows are the filtered ones: a filter is active and no line is being
    /// shown in context. Filter maintenance keeps using `is_filter_active`, so
    /// `filtered_lines` stays exact (and keeps growing) while the context view lasts.
    pub fn rows_filtered(&self) -> bool {
        self.is_filter_active() && self.context.is_none()
    }

    /// The line shown in context, while the context view lasts.
    pub fn context_line(&self) -> Option<usize> {
        self.context.as_ref().map(|c| c.line)
    }

    /// "Show in context": suspends the stream's filters (its own and the global one)
    /// and shows every line with `line` centred and selected, follow paused. Nothing is
    /// recomputed: `leave_context` returns to the filtered view exactly as it was. From
    /// the context view itself it only moves to `line`. Returns false without a filter,
    /// or while the line index is still being built.
    pub fn enter_context(&mut self, line: usize) -> bool {
        if !self.is_filter_active() || self.index_pending || line >= self.total_lines() {
            return false;
        }
        if self.context.is_none() {
            self.context = Some(ContextView {
                line,
                saved_scroll_y: self.current_scroll_y,
                saved_follow: self.follow_tail,
                saved_selection: std::mem::take(&mut self.selection),
                saved_selection_all: self.selection_all,
                saved_anchor: self.selection_anchor,
            });
            self.filter_generation = self.filter_generation.wrapping_add(1);
        } else if let Some(c) = self.context.as_mut() {
            c.line = line;
        }
        self.follow_tail = false;
        self.select_row(line);
        self.pending_jump = Some(line);
        self.view_notice = None;
        true
    }

    /// Back to the filtered view: the selection, follow state and scroll position of
    /// the moment the context view was entered.
    pub fn leave_context(&mut self) {
        let Some(c) = self.context.take() else {
            return;
        };
        self.filter_generation = self.filter_generation.wrapping_add(1);
        self.selection = c.saved_selection;
        self.selection_all = c.saved_selection_all;
        self.selection_anchor = c.saved_anchor;
        self.follow_tail = c.saved_follow;
        self.pending_jump = None;
        if !c.saved_follow {
            if self.wraps_rows() {
                self.wrap_request = Some(WrapScroll::CenterLine(c.line));
            } else {
                self.requested_scroll_y = Some(c.saved_scroll_y);
            }
        }
    }

    /// The expression the filter applies: the current text when it compiles (an empty one
    /// filters nothing), else the last text that did; `expr_error` says why not.
    fn compile_expr(&mut self) -> Option<Arc<crate::filter_expr::FilterExpr>> {
        if !self.filter_expr_mode {
            self.expr_error = None;
            return None;
        }
        let toggles = crate::filter_expr::Toggles {
            case_sensitive: self.filter_case_sensitive,
            is_regex: self.filter_is_regex,
            fields: self.field_parser.is_some(),
        };
        match crate::filter_expr::FilterExpr::compile(&self.filter_expr, toggles) {
            Ok(expr) => {
                self.expr_error = None;
                self.last_valid_expr = Some(self.filter_expr.clone());
                expr.map(Arc::new)
            }
            Err(e) => {
                self.expr_error = Some(e);
                self.last_valid_expr
                    .as_deref()
                    .and_then(|text| crate::filter_expr::FilterExpr::compile(text, toggles).ok())
                    .flatten()
                    .map(Arc::new)
            }
        }
    }

    fn build_filter(&mut self) -> FilterSpec {
        let expr = self.compile_expr();
        let in_expr_mode = self.filter_expr_mode;
        // In expression mode the include terms are kept but do not apply.
        let none: [String; 0] = [];
        let include: &[String] = if in_expr_mode {
            &none
        } else {
            &self.include_terms
        };
        FilterSpec::build(
            include,
            &self.exclude_terms,
            self.filter_case_sensitive,
            self.filter_is_regex,
        )
        .with_levels(self.min_level, self.show_unknown_levels)
        .with_level_window(self.level_window())
        .with_global(self.global_filter.clone())
        .with_parser(self.field_parser.clone())
        .with_expr(expr)
        .with_patterns(self.pattern_filter.clone())
    }

    /// Sets the global filter this stream combines with its own (`None`: off, or no
    /// term). The app passes the same compiled set to every stream; handing the one
    /// already in place again changes nothing.
    pub fn set_global_filter(&mut self, global: Option<Arc<FilterSpec>>) {
        if !self.holds_global_filter(&global) {
            self.global_filter = global.filter(|g| g.has_terms());
            self.refresh_filters();
        }
    }

    /// Whether this stream already applies `global` (the same compiled set, or none).
    pub fn holds_global_filter(&self, global: &Option<Arc<FilterSpec>>) -> bool {
        match (
            &self.global_filter,
            global.as_ref().filter(|g| g.has_terms()),
        ) {
            (None, None) => true,
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }

    /// The global filter this stream applies, if any (for the stream bar badge).
    pub fn global_filter(&self) -> Option<&FilterSpec> {
        self.global_filter.as_deref()
    }

    /// Sets the minimum level a line must have to be visible (`Unknown` turns it off).
    pub fn set_min_level(&mut self, level: LogLevel) {
        if self.min_level != level {
            self.min_level = level;
            self.refresh_filters();
        }
    }

    /// The bytes of a line the level is looked for in.
    pub fn level_window(&self) -> usize {
        self.level_override.unwrap_or(self.level_default)
    }

    /// The stream's own window (`level_bytes=`), when it differs from the setting: one
    /// equal to the setting is kept for the run (the setting may move again) but is not
    /// an override to save.
    pub fn level_override(&self) -> Option<usize> {
        self.level_override.filter(|b| *b != self.level_default)
    }

    /// The `level_detect_bytes` setting, used when the stream has no override.
    pub fn set_level_default(&mut self, bytes: usize) {
        let (window, saved) = (self.level_window(), self.level_override());
        self.level_default =
            bytes.clamp(crate::log_level::MIN_WINDOW, crate::log_level::MAX_WINDOW);
        if self.level_override() != saved {
            self.level_bytes_dirty = true;
        }
        self.redetect_levels_if(window);
    }

    /// The stream's own window; `None` follows the setting.
    pub fn set_level_override(&mut self, bytes: Option<usize>) {
        let bytes =
            bytes.map(|b| b.clamp(crate::log_level::MIN_WINDOW, crate::log_level::MAX_WINDOW));
        if bytes == self.level_override {
            return;
        }
        let (window, saved) = (self.level_window(), self.level_override());
        self.level_override = bytes;
        if self.level_override() != saved {
            self.level_bytes_dirty = true;
        }
        self.redetect_levels_if(window);
    }

    /// The window changed from `before`: the levels found with it are dropped and every
    /// line is examined again (here, or as a `Levels` scan above the job threshold); the
    /// level filter is applied again with the new levels.
    fn redetect_levels_if(&mut self, before: usize) {
        if self.level_window() == before {
            return;
        }
        if self
            .job
            .as_ref()
            .is_some_and(|j| j.kind == ScanKind::Levels)
        {
            self.job = None;
        }
        // A timestamp scan's level batches were made with the old window.
        self.timing_levels_next = None;
        self.truncate_levels(0);
        self.level_counts = Default::default();
        self.error_blocks.clear();
        if self.min_level != LogLevel::Unknown {
            self.refresh_filters();
        }
        self.ensure_levels();
        self.filter_generation = self.filter_generation.wrapping_add(1);
    }

    pub fn set_show_unknown_levels(&mut self, show: bool) {
        if self.show_unknown_levels != show {
            self.show_unknown_levels = show;
            self.refresh_filters();
        }
    }

    /// Level of line `idx`: from the cache when it has been reached, detected on the fly
    /// otherwise (the cache stays a prefix of the index).
    pub fn level_of(&self, idx: usize) -> LogLevel {
        match self.levels.get(idx) {
            Some(&v) => LogLevel::from_u8(v),
            None => self
                .get_line(idx)
                .map(|line| {
                    crate::fields::line_level(
                        self.field_parser.as_deref(),
                        &line,
                        self.level_window(),
                    )
                })
                .unwrap_or(LogLevel::Unknown),
        }
    }

    pub fn level_count(&self, level: LogLevel) -> u64 {
        self.level_counts[level as usize]
    }

    /// True once every indexed line has its level cached (the counters are complete).
    pub fn levels_complete(&self) -> bool {
        self.levels.len() >= self.line_offsets.len()
    }

    fn push_levels(&mut self, fresh: &[u8]) {
        for (idx, &v) in (self.levels.len()..).zip(fresh) {
            self.level_counts[(v as usize).min(LogLevel::COUNT - 1)] += 1;
            let block = idx / ERROR_BLOCK_LINES;
            if self.error_blocks.len() <= block {
                self.error_blocks.resize(block + 1, 0);
            }
            if is_error_level(v) {
                self.error_blocks[block] += 1;
            }
        }
        self.levels.extend_from_slice(fresh);
        self.feed_histogram();
    }

    /// Adds to the histogram the lines that now have both a level and a timestamp. Called
    /// whenever either cache grows, so each line is counted once, right after the work
    /// that produced the second of the two.
    fn feed_histogram(&mut self) {
        let end = self.levels.len().min(self.timestamps.len());
        if end <= self.histogram_len {
            return;
        }
        for idx in self.histogram_len..end {
            self.histogram.add(self.timestamps[idx], self.levels[idx]);
        }
        self.histogram_len = end;
        self.histogram_generation = self.histogram_generation.wrapping_add(1);
    }

    /// Takes the lines `>= keep` out of the histogram, before either cache drops them
    /// (their level and time are still cached). `keep == 0` starts over at one-second
    /// buckets; otherwise the width stays.
    fn truncate_histogram(&mut self, keep: usize) {
        if keep >= self.histogram_len {
            return;
        }
        if keep == 0 {
            self.histogram.reset();
        } else {
            for idx in keep..self.histogram_len {
                self.histogram
                    .remove(self.timestamps[idx], self.levels[idx]);
            }
        }
        self.histogram_len = keep;
        self.histogram_generation = self.histogram_generation.wrapping_add(1);
    }

    /// Lines per level over time of every timed line of the stream, whatever the filters.
    pub fn time_histogram(&self) -> &TimeHistogram {
        &self.histogram
    }

    /// Lines counted by the histogram so far (timed and with a level).
    pub fn histogram_lines(&self) -> usize {
        self.histogram_len
    }

    /// The timeline histogram wants the stream timed: starts timing (in the background for
    /// a large file) unless it is complete or already on its way.
    pub fn request_timeline(&mut self) {
        self.request_timing();
    }

    /// Something outside the stream (the Find results time scope) wants it timed: starts
    /// timing unless it is complete or already on its way.
    pub fn request_timing(&mut self) {
        if self.timestamps_complete() || self.timestamps_wanted {
            return;
        }
        self.request_timestamps();
    }

    /// A from / to pair typed as in the time range popup, read on this stream's display
    /// clock and day: `(from, to)` in cache milliseconds, `None` when a side does not
    /// parse. Meaningful once the stream is timed.
    pub fn read_time_texts(&self, from: &str, to: &str) -> Option<(Option<i64>, Option<i64>)> {
        let (from, from_ok, to, to_ok) = self.parse_time_texts(from, to);
        (from_ok && to_ok).then_some((from, to))
    }

    /// Detected levels (`LogLevel as u8`) of the cached prefix of the lines.
    pub fn cached_levels(&self) -> &[u8] {
        &self.levels
    }

    /// ERROR and FATAL lines per block of `ERROR_BLOCK_LINES` lines of the cached prefix.
    pub fn error_block_counts(&self) -> &[u32] {
        &self.error_blocks
    }

    /// ERROR and FATAL lines among `lines`, counting only lines whose level is cached:
    /// whole blocks from the block counts, the partial ends from the level cache.
    pub fn error_lines_in(&self, lines: std::ops::Range<usize>) -> u64 {
        let end = lines.end.min(self.levels.len());
        let mut at = lines.start.min(end);
        let mut count = 0u64;
        while at < end {
            let block = at / ERROR_BLOCK_LINES;
            let block_start = block * ERROR_BLOCK_LINES;
            let block_end = block_start + ERROR_BLOCK_LINES;
            if at == block_start && block_end <= end {
                count += u64::from(self.error_blocks[block]);
                at = block_end;
            } else {
                let stop = block_end.min(end);
                count += self.levels[at..stop]
                    .iter()
                    .filter(|&&v| is_error_level(v))
                    .count() as u64;
                at = stop;
            }
        }
        count
    }

    /// Whether every indexed line has been timed.
    pub fn timestamps_complete(&self) -> bool {
        self.timestamps.len() >= self.line_offsets.len()
    }

    /// Effective timestamp of a line: its own, or the one it inherits from the entry it
    /// continues. `None` when the line has not been timed yet or precedes the first time.
    pub fn line_timestamp(&self, idx: usize) -> Option<i64> {
        match self.timestamps.get(idx) {
            Some(&NO_TIMESTAMP) | None => None,
            Some(&millis) => Some(millis),
        }
    }

    /// Share of timed lines that carried a timestamp of their own. `None` until enough
    /// lines have been timed to judge.
    pub fn timestamp_rate(&self) -> Option<f32> {
        let timed = self.timestamps.len();
        if timed < TIMESTAMP_RATE_SAMPLE.min(self.line_offsets.len().max(1)) {
            return None;
        }
        (timed > 0).then_some(self.timestamps_parsed as f32 / timed as f32)
    }

    /// Share of timed lines a window can place in time: those with a timestamp of their
    /// own or inherited from the entry they continue (a stack trace line). Only the lines
    /// before the first timestamp have none, and they form a prefix of the cache, so the
    /// count is a binary search. `None` until enough lines have been timed to judge.
    pub fn timestamp_coverage(&self) -> Option<f32> {
        let timed = self.timestamps.len();
        if timed < TIMESTAMP_RATE_SAMPLE.min(self.line_offsets.len().max(1)) {
            return None;
        }
        let untimed = if self.timestamps_parsed == 0 {
            timed
        } else {
            self.timestamps.partition_point(|&ts| ts == NO_TIMESTAMP)
        };
        (timed > 0).then(|| (timed - untimed) as f32 / timed as f32)
    }

    /// Whether a time window is currently narrowing the view.
    pub fn is_time_filtered(&self) -> bool {
        self.time_from.is_some() || self.time_to.is_some()
    }

    /// Whether the time range and the time jump can work on this stream at all: most of
    /// its lines can be placed in time. A log made mostly of stack traces qualifies, since
    /// every trace line inherits the timestamp of its entry.
    pub fn timestamps_usable(&self) -> bool {
        self.timestamp_coverage()
            .map(|rate| rate >= MIN_TIMESTAMP_RATE)
            .unwrap_or(false)
    }

    /// The timestamp cache as it stands: the effective timestamps of the timed prefix, how
    /// many of those lines carried a timestamp of their own, the out-of-order flag and the
    /// format that matched last. For the tests and the benchmark, which compare the
    /// background scan with the synchronous fill.
    #[doc(hidden)]
    pub fn timestamp_cache(&self) -> (&[i64], usize, bool, crate::timestamp::FormatHint) {
        (
            &self.timestamps,
            self.timestamps_parsed,
            self.timestamps_unordered,
            self.timestamp_hint,
        )
    }

    /// Times the next chunk of untimed lines and reports whether the cache is complete.
    /// The synchronous path; `scan_job`'s `Timestamps` scan applies the same rules on a
    /// worker thread when a large part of the file is still untimed.
    pub fn fill_timestamps(&mut self) -> bool {
        let from = self.timestamps.len();
        let total = self.total_lines();
        if from >= total {
            return true;
        }
        let to = (from + TIMESTAMP_FILL_BUDGET).min(total);
        let mut inherited = if from == 0 {
            NO_TIMESTAMP
        } else {
            self.timestamps[from - 1]
        };
        let mut hint = self.timestamp_hint;
        let mut parsed = 0usize;
        let mut unordered = false;
        let mut fresh = Vec::with_capacity(to - from);
        let parser = self.field_parser.clone();
        let parser = parser.as_deref();
        self.scan_lines(from, to, |_, text| {
            // A line without a timestamp of its own belongs to the entry above it.
            if let Some((millis, format)) = crate::fields::line_timestamp(parser, text, hint) {
                hint = format;
                parsed += 1;
                if inherited != NO_TIMESTAMP && millis < inherited {
                    unordered = true;
                }
                inherited = millis;
            }
            fresh.push(inherited);
            true
        });
        self.timestamps.extend_from_slice(&fresh);
        self.note_out_of_order(from);
        self.timestamp_hint = hint;
        self.timestamps_parsed += parsed;
        self.timestamps_unordered |= unordered;
        self.feed_histogram();
        self.timestamps.len() >= self.total_lines()
    }

    /// Forgets the cached timestamps of lines `>= keep` (the index changed from there).
    fn truncate_timestamps(&mut self, keep: usize) {
        self.truncate_histogram(keep);
        if self.timestamps.len() <= keep {
            return;
        }
        // The parsed count cannot be corrected line by line without re-reading them, and a
        // rewritten tail is small compared to the file: start the rate over from what is
        // left rather than carry a wrong one.
        self.timestamps.truncate(keep);
        self.out_of_order.retain(|&(line, _)| line < keep);
        if keep == 0 {
            self.out_of_order_more = 0;
        }
        self.timestamps_parsed = self.timestamps_parsed.min(keep);
        if keep == 0 {
            self.timestamp_hint = crate::timestamp::FormatHint::default();
            self.timestamps_unordered = false;
        }
    }

    /// Forgets the cached levels of lines `>= keep` (the index changed from there).
    fn truncate_levels(&mut self, keep: usize) {
        self.truncate_histogram(keep);
        if self.levels.len() <= keep {
            return;
        }
        for (idx, &v) in self.levels.iter().enumerate().skip(keep) {
            let slot = &mut self.level_counts[(v as usize).min(LogLevel::COUNT - 1)];
            *slot = slot.saturating_sub(1);
            if is_error_level(v) {
                let block = &mut self.error_blocks[idx / ERROR_BLOCK_LINES];
                *block = block.saturating_sub(1);
            }
        }
        self.levels.truncate(keep);
        self.error_blocks.truncate(keep.div_ceil(ERROR_BLOCK_LINES));
    }

    /// Detects the levels of the lines not cached yet: synchronously when the remaining
    /// bytes are below the job threshold, otherwise on a worker thread once no other
    /// scan is running (a `Levels` job has the lowest priority).
    fn ensure_levels(&mut self) {
        if self.index_pending {
            return;
        }
        let from = self.levels.len();
        let total = self.total_lines();
        if from >= total {
            return;
        }
        let remaining = self.source.len().saturating_sub(self.line_offsets[from]);
        if remaining > self.job_threshold_bytes {
            if self.job.is_none() {
                self.start_job(JobSpec::Levels, from);
            }
            return;
        }
        let mut fresh = Vec::with_capacity(total - from);
        let window = self.level_window();
        let parser = self.field_parser.clone();
        self.scan_lines(from, total, |_, text| {
            fresh.push(crate::fields::line_level(parser.as_deref(), text, window) as u8);
            true
        });
        self.push_levels(&fresh);
    }

    /// First include term: the stream bar's include field and the `--filter` option.
    pub fn include_filter(&self) -> &str {
        self.include_terms.first().map_or("", String::as_str)
    }

    /// First exclude term: the stream bar's exclude field and the `--exclude` option.
    pub fn exclude_filter(&self) -> &str {
        self.exclude_terms.first().map_or("", String::as_str)
    }

    /// Every include term row, empty ones included.
    pub fn include_terms(&self) -> &[String] {
        &self.include_terms
    }

    /// The include side as the bars show it in one line: the expression in expression
    /// mode, else the first include term.
    pub fn include_display(&self) -> &str {
        if self.filter_expr_mode {
            &self.filter_expr
        } else {
            self.include_filter()
        }
    }

    /// Whether the include side is an expression (`filter_expr`).
    pub fn filter_expr_mode(&self) -> bool {
        self.filter_expr_mode
    }

    /// The expression as typed (kept while in term mode too).
    pub fn filter_expr(&self) -> &str {
        &self.filter_expr
    }

    /// The expression the filter applies now (the last valid one), `None` in term mode or
    /// without one.
    pub fn applied_expr(&self) -> Option<String> {
        self.filter.expr.as_ref().map(|e| e.text.clone())
    }

    /// Whether an expression filters the include side now.
    pub fn filter_is_active_expr(&self) -> bool {
        self.filter.expr.is_some()
    }

    /// Why the expression as typed does not compile (the last valid one filters).
    pub fn expr_error(&self) -> Option<&crate::filter_expr::ExprError> {
        self.expr_error.as_ref()
    }

    /// Switches between include terms and an expression. The first switch to an empty
    /// expression builds it from the include terms; both sides keep their text.
    pub fn set_filter_expr_mode(&mut self, on: bool) {
        if on == self.filter_expr_mode {
            return;
        }
        if on && self.filter_expr.trim().is_empty() {
            let fields = self.field_parser.is_some();
            self.filter_expr = crate::filter_expr::from_terms(&self.include_terms, fields);
        }
        self.filter_expr_mode = on;
        self.refresh_filters();
    }

    /// Restores a saved mode and expression as they were (an empty expression stays
    /// empty, not built from the terms).
    pub fn restore_filter_expr(&mut self, on: bool, text: &str) {
        if on == self.filter_expr_mode && text == self.filter_expr {
            return;
        }
        self.filter_expr = text.to_string();
        self.filter_expr_mode = on;
        self.refresh_filters();
    }

    /// Sets the expression (applied in expression mode).
    pub fn set_filter_expr(&mut self, text: &str) {
        if text == self.filter_expr {
            return;
        }
        self.filter_expr = text.to_string();
        if self.filter_expr_mode {
            self.refresh_filters();
        }
    }

    pub fn exclude_terms(&self) -> &[String] {
        &self.exclude_terms
    }

    /// Replaces the first include term, keeping the others.
    pub fn set_include_filter(&mut self, filter: &str) {
        set_first_term(&mut self.include_terms, filter);
        self.refresh_filters();
    }

    pub fn set_exclude_filter(&mut self, filter: &str) {
        set_first_term(&mut self.exclude_terms, filter);
        self.refresh_filters();
    }

    /// Adds `term` as an include (or exclude) term, in the first empty row or a new one.
    /// Returns false when the side holds `MAX_FILTER_TERMS` terms already; a term already
    /// there is not added twice.
    pub fn add_filter_term(&mut self, term: &str, include: bool) -> bool {
        let (mut inc, mut exc) = (self.include_terms.clone(), self.exclude_terms.clone());
        let side = if include { &mut inc } else { &mut exc };
        if side.iter().any(|t| t == term) {
            return true;
        }
        if let Some(slot) = side.iter_mut().find(|t| t.is_empty()) {
            *slot = term.to_string();
        } else if side.len() < MAX_FILTER_TERMS {
            side.push(term.to_string());
        } else {
            return false;
        }
        self.set_filter_terms(inc, exc);
        true
    }

    /// Replaces both term lists (capped at `MAX_FILTER_TERMS` each) in one recomputation.
    /// Rows added or removed empty change nothing visible: they skip the recomputation,
    /// which on a large file is a background scan.
    pub fn set_filter_terms(&mut self, mut include: Vec<String>, mut exclude: Vec<String>) {
        include.truncate(MAX_FILTER_TERMS);
        exclude.truncate(MAX_FILTER_TERMS);
        let non_empty =
            |v: &[String]| -> Vec<String> { v.iter().filter(|t| !t.is_empty()).cloned().collect() };
        let same = non_empty(&include) == non_empty(&self.include_terms)
            && non_empty(&exclude) == non_empty(&self.exclude_terms);
        self.include_terms = include;
        self.exclude_terms = exclude;
        if same {
            // Same filter, rows moved: only the per-row error flags need the new order.
            self.filter = self.build_filter();
        } else {
            self.refresh_filters();
        }
    }

    /// Non-empty include terms after the first: the `+N` badge of the include field.
    pub fn extra_include_terms(&self) -> usize {
        non_empty_after_first(&self.include_terms)
    }

    pub fn extra_exclude_terms(&self) -> usize {
        non_empty_after_first(&self.exclude_terms)
    }

    /// Whether include term `i` is a regex that does not compile (it matches nothing).
    pub fn include_term_invalid(&self, i: usize) -> bool {
        self.filter.include.get(i).is_some_and(|t| t.invalid)
    }

    pub fn exclude_term_invalid(&self, i: usize) -> bool {
        self.filter.exclude.get(i).is_some_and(|t| t.invalid)
    }

    /// The field term include term `i` reads as (`status>=500`), on a stream with a parser.
    pub fn include_term_field(&self, i: usize) -> Option<&crate::fields::FieldTerm> {
        self.filter.include.get(i).and_then(|t| t.field.as_ref())
    }

    pub fn exclude_term_field(&self, i: usize) -> Option<&crate::fields::FieldTerm> {
        self.filter.exclude.get(i).and_then(|t| t.field.as_ref())
    }

    /// Replaces the terms, the case and regex toggles and the level stage of the filter
    /// in one recomputation, and with `time` the time range as typed (a preset without
    /// one leaves the window as it is). Returns nothing: a time text that does not parse
    /// sets `time_range_error`, as typing it would.
    pub fn set_filter_state(&mut self, state: &crate::filter_preset::FilterState) {
        let mut include = state.include.clone();
        let mut exclude = state.exclude.clone();
        include.truncate(MAX_FILTER_TERMS);
        exclude.truncate(MAX_FILTER_TERMS);
        self.include_terms = include;
        self.exclude_terms = exclude;
        // A preset in expression mode brings its expression; one in term mode switches
        // back to the terms and keeps the stream's expression for later.
        match &state.expr {
            Some(expr) => {
                self.filter_expr = expr.clone();
                self.filter_expr_mode = true;
            }
            None => self.filter_expr_mode = false,
        }
        self.filter_case_sensitive = state.case_sensitive;
        self.filter_is_regex = state.is_regex;
        self.min_level = state.min_level;
        self.show_unknown_levels = state.show_unknown_levels;
        let generation = self.filter_generation;
        if let Some((from, to)) = &state.time {
            // A window that changes refreshes the filter itself, fields above included.
            let (from_ok, to_ok) = self.apply_time_range_text(from, to);
            self.time_range_error = !from_ok || !to_ok;
        }
        if self.filter_generation == generation {
            self.refresh_filters();
        }
    }

    pub fn set_encoding(&mut self, encoding: FileEncoding) {
        self.encoding = encoding;
        self.encoding_pending = false;
        // Read from the start again: only the head is sampled for colour codes.
        self.ansi_head_end = self.source.len();
        self.rebuild_line_index();
    }

    pub fn rebuild_line_index(&mut self) {
        // The file was truncated, rewritten or re-decoded: row indices no longer mean the same,
        // and a context view has nothing to return to.
        self.context = None;
        self.reload_generation = self.reload_generation.wrapping_add(1);
        // Hidden lines are numbers of the old index: they no longer name the same lines.
        if !self.user_hidden.is_empty() {
            self.user_hidden.clear();
            self.hidden_dirty = true;
            self.hidden_cleared = true;
        }
        self.record_tails.clear();
        self.record_scan_next = 0;
        self.record_open = None;
        self.hidden.clear();
        // The JSON rows' trees and folds named lines of the old index.
        self.expanded_json_lines.clear();
        self.json_open.clear();
        self.json_trees.get_mut().clear();
        self.job = None;
        // New content: groups and expanded groups start over, detected once filtered.
        self.collapse.reset();
        self.collapse_after_job = None;
        self.collapse_dirty = self.collapse.mode.is_on().then_some(0);
        self.index_pending = false;
        self.index_ms
            .get_or_insert(self.index_started.elapsed().as_millis() as u64);
        self.pending_refresh_from = None;
        self.clear_selection();
        self.reset_bookmarks();
        self.time_anchor = None;
        self.rebuild_line_index_from(0);
        // Automatic bookmarks follow the new content.
        self.recompute_auto_bookmarks();
    }

    /// Rebuilds the line offsets and refreshes the derived state (filter visibility,
    /// search matches). Lines before `unchanged_lines` are known to be identical to the
    /// previous index, so their derived state is kept instead of being rescanned.
    fn rebuild_line_index_from(&mut self, unchanged_lines: usize) {
        if unchanged_lines == 0 {
            // New content (reload, rotation, another encoding).
            self.restart_stats();
            self.restart_operations();
            self.restart_patterns(true);
            self.restart_plots();
            self.cancel_query_on_reload();
            if let Some(e) = self.explain.as_mut() {
                // A snapshot of the old content.
                e.stale = e.result.is_some() || e.job.is_some();
            }
        }
        let mut total_len = self.source.len();
        // Auto mode looks for colour codes in the head of the file, then in each append
        // until it finds one. Switching to render on appended data changes the text of
        // every line: their derived state is rebuilt from the start (the index itself
        // stays incremental).
        let examined_from = if unchanged_lines == 0 {
            self.bom_len()
        } else {
            self.line_offsets
                .get(unchanged_lines)
                .copied()
                .unwrap_or(total_len)
        };
        let derived_from = if self.detect_ansi(examined_from) && unchanged_lines > 0 {
            self.job = None;
            self.pending_refresh_from = None;
            self.markdown_text_cache = None;
            self.ansi_switched_at = Some(Instant::now());
            // The rules now see every line without its escapes: match them all again
            // (the job dropped above may have been an automatic-bookmark scan).
            self.restart_auto_bookmarks();
            0
        } else {
            unchanged_lines
        };
        // The level and timestamp caches follow the index: drop what a running level or
        // timestamp scan would push out of order, and forget the lines that are about to
        // be rescanned. Both scans resume from their prefix afterwards.
        if self
            .job
            .as_ref()
            .map(|j| matches!(j.kind, ScanKind::Levels | ScanKind::Timestamps))
            .unwrap_or(false)
        {
            self.job = None;
        }
        self.truncate_levels(derived_from);
        self.truncate_timestamps(derived_from);
        // A character selection keeps the text its row showed: a row read again (or every
        // row, when the whole file is) may show other text.
        if self
            .char_selection
            .as_ref()
            .is_some_and(|sel| derived_from == 0 || sel.line >= derived_from)
        {
            self.char_selection = None;
        }
        if derived_from == 0 {
            self.hold_time_window();
            if unchanged_lines == 0 && !self.search_scope.is_all() {
                self.search_scope = SearchScope::All;
                self.search_scope_reset = true;
            }
        }
        if unchanged_lines == 0 && total_len > self.index_job_threshold_bytes {
            // Large file: index on a worker thread; the view shows lines as they arrive.
            self.mark_collapse_dirty(0);
            self.line_offsets = Vec::new();
            self.clear_filtered();
            self.filter_generation = self.filter_generation.wrapping_add(1);
            self.clear_search_hits();
            self.search_byte_matches = Vec::new();
            self.current_match_idx = None;
            self.max_line_bytes = 0;
            self.buffer_generation = self.buffer_generation.wrapping_add(1);
            self.scroll_to_line = None;
            self.index_pending = true;
            self.index_started = Instant::now();
            self.pending_filter = self.filter.is_active();
            self.pending_search = !self.last_searched_query.is_empty();
            self.start_job(JobSpec::Index, 0);
            return;
        }
        if total_len == 0 {
            self.line_offsets = Vec::new();
            self.max_line_bytes = 0;
            self.max_detected_width = self.max_detected_width.max(120.0);
            self.buffer_generation = self.buffer_generation.wrapping_add(1);
            self.scroll_to_line = None;
            if self.wants_timestamps() {
                // Nothing to time: a held window applies at once, over no lines.
                self.request_timestamps();
            }
            self.refresh_derived_state_from(0);
            return;
        }

        let bom_len = self.bom_len();
        let char_bytes: u64 = match self.encoding {
            FileEncoding::UnicodeLe | FileEncoding::UnicodeBe => 2,
            _ => 1,
        };

        // Incremental scan: keep the offsets of the lines known to be unchanged and rescan
        // only from the start of the first changed line (the previously last, maybe partial,
        // line). The bytes are streamed in chunks straight from the file and never kept.
        let (scan_from, mut max_bytes) =
            if unchanged_lines > 0 && unchanged_lines < self.line_offsets.len() {
                let from = self.line_offsets[unchanged_lines];
                self.line_offsets.truncate(unchanged_lines);
                (from.min(total_len), self.max_line_bytes)
            } else {
                self.line_offsets = Vec::new();
                (bom_len.min(total_len), 0usize)
            };

        if scan_from < total_len {
            self.line_offsets.push(scan_from);
        }
        let mut prev_offset = scan_from;
        let mut chunk = vec![0u8; SCAN_CHUNK];
        let mut pos = scan_from;
        while pos < total_len {
            let want = ((total_len - pos) as usize).min(chunk.len());
            let n = match self.source.read_direct(pos, &mut chunk[..want]) {
                Ok(n) if n > 0 => n,
                _ => break,
            };
            match self.encoding {
                FileEncoding::Utf8 | FileEncoding::Ascii | FileEncoding::Ansi => {
                    for rel in memchr::memchr_iter(b'\n', &chunk[..n]) {
                        let i = pos + rel as u64;
                        let len = (i - prev_offset) as usize;
                        if len > max_bytes {
                            max_bytes = len;
                        }
                        if i + 1 < total_len {
                            self.line_offsets.push(i + 1);
                            prev_offset = i + 1;
                        }
                    }
                    pos += n as u64;
                }
                FileEncoding::UnicodeLe | FileEncoding::UnicodeBe => {
                    let (lo, hi) = if self.encoding == FileEncoding::UnicodeLe {
                        (0x0A, 0x00)
                    } else {
                        (0x00, 0x0A)
                    };
                    let n_even = n & !1;
                    if n_even == 0 {
                        break;
                    }
                    let mut k = 0;
                    while k + 1 < n_even {
                        if chunk[k] == lo && chunk[k + 1] == hi {
                            let i = pos + k as u64;
                            let len = ((i - prev_offset) / 2) as usize;
                            if len > max_bytes {
                                max_bytes = len;
                            }
                            if i + 2 < total_len {
                                self.line_offsets.push(i + 2);
                                prev_offset = i + 2;
                            }
                        }
                        k += 2;
                    }
                    pos += n_even as u64;
                }
            }
        }
        if pos < total_len {
            total_len = pos;
            self.file_size = pos;
            self.source.set_len(pos);
            self.line_offsets.retain(|&off| off < total_len);
        }
        // Length of the final (possibly unterminated) line, without its newline.
        let tail = self
            .source
            .read_to_vec(total_len.saturating_sub(char_bytes), char_bytes as usize);
        let ends_with_newline = match self.encoding {
            FileEncoding::UnicodeLe => tail == [0x0A, 0x00],
            FileEncoding::UnicodeBe => tail == [0x00, 0x0A],
            _ => tail == *b"\n",
        };
        let trailing = if ends_with_newline { char_bytes } else { 0 };
        let last_len = (total_len
            .saturating_sub(prev_offset)
            .saturating_sub(trailing)
            / char_bytes) as usize;
        if last_len > max_bytes {
            max_bytes = last_len;
        }
        self.max_line_bytes = max_bytes;
        let estimated_width = (max_bytes as f32) * 8.5 + 120.0;
        self.max_detected_width = self.max_detected_width.max(estimated_width);
        self.buffer_generation = self.buffer_generation.wrapping_add(1);
        if self
            .scroll_to_line
            .map(|l| l >= self.total_lines())
            .unwrap_or(false)
        {
            self.scroll_to_line = None;
        }
        // Time the new lines before refreshing the view: the window filter reads their
        // timestamps. A timed stream stays timed as it grows.
        if self.wants_timestamps() || !self.timestamps.is_empty() {
            self.request_timestamps();
        }
        self.refresh_derived_state_from(derived_from);
        self.ensure_levels();
    }

    /// Every line is about to be timed again, and a window over an empty cache would hide
    /// the whole file: holds the window until timing finishes. The fields are re-read
    /// then, so a rotated log gets the day of its own first line.
    fn hold_time_window(&mut self) {
        if !self.is_time_filtered() {
            return;
        }
        self.pending_window = Some(
            if self.time_from_text.trim().is_empty() && self.time_to_text.trim().is_empty() {
                PendingWindow::Range(self.time_from, self.time_to)
            } else {
                PendingWindow::Texts
            },
        );
        self.time_from = None;
        self.time_to = None;
    }

    // ----- ANSI escape sequences -----

    /// The mode the stream behaves in: `Auto` is render once an SGR sequence was found,
    /// raw until then (identical to the others on a log without escapes).
    pub fn ansi_effective(&self) -> AnsiMode {
        match self.ansi_mode {
            AnsiMode::Auto if self.ansi_detected => AnsiMode::Render,
            AnsiMode::Auto => AnsiMode::Raw,
            mode => mode,
        }
    }

    /// Whether the text features see the lines without their escape sequences.
    fn strips_ansi(&self) -> bool {
        self.ansi_effective().strips()
    }

    /// Whether auto mode switched to render on appended data less than 5 seconds ago.
    pub fn ansi_switch_notice(&self) -> bool {
        self.ansi_switched_at
            .map(|at| at.elapsed() < SWITCH_NOTICE_DURATION)
            .unwrap_or(false)
    }

    /// Chooses how escape sequences are handled. When the resulting behaviour changes,
    /// the text of every line changes with it: see `line_text_changed`.
    pub fn set_ansi_mode(&mut self, mode: AnsiMode) {
        if self.ansi_mode == mode {
            return;
        }
        let before = self.ansi_effective();
        self.ansi_mode = mode;
        self.ansi_dirty = true;
        self.ansi_switched_at = None;
        if mode == AnsiMode::Auto && !self.index_pending {
            // Back to auto: look at the head again, like at open (the whole stream is
            // not read again on a click).
            let head = self.bom_len();
            let head_end = self.ansi_head_end;
            self.ansi_head_end = self.source.len();
            self.detect_ansi(head);
            self.ansi_head_end = head_end;
        }
        if self.ansi_effective() != before {
            self.line_text_changed();
        }
    }

    /// Auto-detection on the bytes from `from`: returns true when it finds the stream's
    /// first SGR sequence. Of the content the stream held when read from the start (before
    /// `ansi_head_end`) at most `DETECT_SAMPLE_BYTES` are sampled, so opening a large file
    /// stays cheap; every appended byte after it is examined, in chunks, however large
    /// the append (a decompressed stream arrives in chunks of a megabyte). A no-op outside
    /// auto mode and once a sequence was found (the switch happens at most once per stream).
    fn detect_ansi(&mut self, from: u64) -> bool {
        if self.ansi_mode != AnsiMode::Auto || self.ansi_detected {
            return false;
        }
        let end = self.source.len();
        if from >= end {
            return false;
        }
        let head_end = self.ansi_head_end.min(end);
        let mut found = false;
        if from < head_end {
            let len = ((head_end - from) as usize).min(crate::ansi::DETECT_SAMPLE_BYTES);
            found = self.sgr_in(&self.source.read_to_vec(from, len));
        }
        if !found && end > head_end.max(from) {
            found = self.sgr_in_range(head_end.max(from), end);
        }
        self.ansi_detected = found;
        found
    }

    /// True when the bytes `[from, end)` hold an SGR sequence. Read straight from the file
    /// in chunks (the block cache is left to the view); the chunks overlap so a sequence
    /// across a boundary is seen. Bytes without an `ESC` cost a `memchr` pass.
    fn sgr_in_range(&self, from: u64, end: u64) -> bool {
        const CHUNK: usize = 256 * 1024;
        const OVERLAP: u64 = 256;
        let mut buf = vec![0u8; CHUNK.min((end - from) as usize)];
        let mut pos = from;
        while pos < end {
            let len = ((end - pos) as usize).min(buf.len());
            let n = match self.source.read_direct(pos, &mut buf[..len]) {
                Ok(n) if n > 0 => n,
                _ => return false,
            };
            if self.sgr_in(&buf[..n]) {
                return true;
            }
            let next = pos + n as u64;
            if next >= end {
                break;
            }
            // Step back by an even amount, so UTF-16 chunks stay aligned.
            pos = if n as u64 > OVERLAP {
                next - OVERLAP
            } else {
                next
            };
        }
        false
    }

    /// True when the raw bytes `bytes`, read at an even offset, hold an SGR sequence.
    fn sgr_in(&self, bytes: &[u8]) -> bool {
        match self.encoding {
            FileEncoding::UnicodeLe | FileEncoding::UnicodeBe => {
                let even = bytes.len() & !1;
                let text = decode_content(&bytes[..even], self.encoding, true);
                crate::ansi::contains_sgr(text.as_bytes())
            }
            _ => crate::ansi::contains_sgr(bytes),
        }
    }

    /// The text of every line changed while the line index did not (the ANSI mode): the
    /// level and timestamp caches start over and the filters and the search run again,
    /// as after a rewrite, without re-reading the line offsets.
    fn line_text_changed(&mut self) {
        self.buffer_generation = self.buffer_generation.wrapping_add(1);
        self.markdown_text_cache = None;
        if self.index_pending {
            // Nothing is derived yet: the index job ends with the refreshes it deferred.
            return;
        }
        let timed = !self.timestamps.is_empty();
        self.job = None;
        self.pending_refresh_from = None;
        self.truncate_levels(0);
        self.truncate_timestamps(0);
        self.hold_time_window();
        if timed || self.wants_timestamps() {
            self.request_timestamps();
        }
        self.refresh_derived_state_from(0);
        self.ensure_levels();
    }

    /// The field parser the user chose (`Auto` unless forced).
    pub fn field_choice(&self) -> &ParserChoice {
        &self.field_choice
    }

    /// What auto detection found (`Json`, `Logfmt`), `None` when nothing or not run yet.
    pub fn field_auto(&self) -> Option<&ParserChoice> {
        self.field_auto.as_ref()
    }

    /// The parser the stream's fields are read with, if any.
    pub fn field_parser(&self) -> Option<&Arc<FieldParser>> {
        self.field_parser.as_ref()
    }

    /// Why a forced regex parser gives no parser (it does not compile or has no named
    /// group).
    pub fn field_error(&self) -> Option<&str> {
        self.field_error.as_deref()
    }

    /// Chooses the field parser. `Auto` runs detection again on the current lines.
    pub fn set_field_choice(&mut self, choice: ParserChoice) {
        if self.field_choice == choice {
            return;
        }
        self.field_choice = choice;
        self.fields_dirty = true;
        self.field_error = None;
        let first = self.first_record_line();
        match self.field_choice.build_for(first.as_deref()) {
            Ok(parser) => self.set_field_parser(parser),
            Err(e) => {
                self.field_error = Some(e);
                self.set_field_parser(None);
            }
        }
        if self.field_detecting() {
            self.field_auto = None;
            self.field_detected_at = None;
            self.detect_fields();
        }
    }

    /// Builds the parser again after the log formats changed: a stream on a format reads
    /// with the format's new version (or detection, when it is gone), an automatic one is
    /// detected again.
    pub fn reload_field_parser(&mut self) {
        // Whether the format read with now is gone or was changed.
        let stale = match self.field_parser.as_deref() {
            Some(FieldParser::Format(f)) => crate::log_format::library()
                .find(f.name())
                .is_none_or(|new| new.spec != f.spec || new.builtin != f.builtin),
            _ => false,
        };
        match self.field_choice.clone() {
            ParserChoice::Auto => {
                if stale {
                    self.set_field_parser(None);
                }
                self.field_auto = None;
                self.field_detected_at = None;
                self.detect_fields();
            }
            ParserChoice::Format(_) if self.field_error.is_some() => {
                // A missing format may be back.
                let choice = std::mem::replace(&mut self.field_choice, ParserChoice::Off);
                self.set_field_choice(choice);
            }
            choice @ (ParserChoice::Format(_) | ParserChoice::Apache | ParserChoice::Syslog)
                if stale =>
            {
                self.field_choice = ParserChoice::Off;
                self.set_field_choice(choice);
            }
            _ => {}
        }
    }

    /// Whether detection picks the parser: automatic, or a saved format that is missing
    /// (the chip says so).
    fn field_detecting(&self) -> bool {
        match &self.field_choice {
            ParserChoice::Auto => true,
            ParserChoice::Format(_) => self.field_error.is_some(),
            _ => false,
        }
    }

    fn set_field_parser(&mut self, parser: Option<Arc<FieldParser>>) {
        let same = match (&self.field_parser, &parser) {
            (None, None) => true,
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            _ => false,
        };
        if !same {
            // Another parser reads other fields: the statistics count again.
            self.restart_stats();
            self.restart_operations();
            self.restart_patterns(true);
            self.restart_plots();
            // A table opens in the column view, unless the view was chosen already.
            if matches!(parser.as_deref(), Some(FieldParser::Delimited(_)))
                && !self.field_view_chosen
            {
                self.show_fields_view(true);
            }
            self.field_parser = parser;
            self.parser_generation = self.parser_generation.wrapping_add(1);
            // Another parser gives other keys: sample them again.
            self.field_catalogue.clear();
            self.field_rows.clear();
            self.field_catalogue_due = self.field_parser.is_some();
            self.sample_field_catalogue();
            // The terms read as field terms with a parser only, and the levels and
            // timestamps come from the fields: the filter is built again and both caches
            // start over, the line index staying as it is.
            self.filter = self.build_filter();
            self.line_text_changed();
            // A log format says which clock the log writes, unless the stream was told
            // (`effective_source_zone`).
            let zone = match self.field_parser.as_deref() {
                Some(FieldParser::Format(f)) => {
                    crate::timestamp::SourceZone::from_config(&f.spec.timestamp_zone)
                        .filter(|z| *z != crate::timestamp::SourceZone::Local)
                }
                _ => None,
            };
            if zone != self.format_zone {
                self.format_zone = zone;
                self.reread_time_window();
            }
        }
    }

    /// The first `fields::DETECT_LINES` non-continuation lines (at most
    /// `fields::DETECT_BYTES`), read for detection and for the field catalogue.
    /// Continuation lines are skipped up to a bound: a stream of stack traces must not be
    /// read to its end.
    fn field_sample(&self) -> Vec<String> {
        use crate::fields::{DETECT_BYTES, DETECT_LINES};
        let mut sample: Vec<String> = Vec::new();
        let mut bytes = 0;
        for idx in 0..self.total_lines().min(DETECT_LINES * 4) {
            if sample.len() >= DETECT_LINES || bytes >= DETECT_BYTES {
                break;
            }
            let Some(row) = self.get_row(idx) else {
                break;
            };
            if Self::is_stacktrace_continuation(&row.line) {
                continue;
            }
            bytes += row.line.len();
            sample.push(row.line);
        }
        sample
    }

    /// Fills the field catalogue from the sample, once the index allows reading it.
    fn sample_field_catalogue(&mut self) {
        if !self.field_catalogue_due || self.index_pending {
            return;
        }
        let Some(parser) = self.field_parser.clone() else {
            self.field_catalogue_due = false;
            return;
        };
        if self.total_lines() == 0 {
            return;
        }
        self.field_catalogue_due = false;
        for line in self.field_sample() {
            crate::fields::scan(&parser, &line, &mut self.field_spans);
            for field in self.field_spans.iter(&line) {
                let chars = field.value().chars().count();
                self.field_catalogue.note(field.key, chars, true);
            }
        }
    }

    /// Whether the column view is on (it shows only while a parser is active).
    pub fn fields_view(&self) -> bool {
        self.field_view
    }

    pub fn set_fields_view(&mut self, on: bool) {
        self.field_view_chosen = true;
        self.show_fields_view(on);
    }

    /// `set_fields_view` without marking the choice as the user's.
    fn show_fields_view(&mut self, on: bool) {
        if self.field_view != on {
            self.field_view = on;
            self.fields_dirty = true;
            // The record tails leave the view in the column view only.
            if !self.record_tails.is_empty() {
                self.rebuild_hidden();
                self.hidden_changed(false);
            }
        }
    }

    /// Whether the rows are drawn as columns now: the view is on and a parser active.
    pub fn columns_shown(&self) -> bool {
        self.field_view && self.field_parser.is_some()
    }

    /// The columns chosen by the user, in order; empty when they are the defaults.
    pub fn chosen_field_columns(&self) -> &[String] {
        &self.field_columns
    }

    /// The columns shown, in order: the chosen ones, else the log format's, else the
    /// catalogue's defaults.
    pub fn field_columns(&self) -> Vec<String> {
        if let (true, Some(FieldParser::Format(f))) =
            (self.field_columns.is_empty(), self.field_parser.as_deref())
        {
            if !f.spec.columns.is_empty() {
                return f.spec.columns.clone();
            }
        }
        if self.field_columns.is_empty() {
            self.field_catalogue.default_columns()
        } else {
            self.field_columns.clone()
        }
    }

    /// Chooses the columns shown, in order (an empty list is back to the defaults).
    pub fn set_field_columns(&mut self, columns: Vec<String>) {
        let mut seen = HashSet::new();
        let columns: Vec<String> = columns
            .into_iter()
            .filter(|c| !c.is_empty() && seen.insert(c.clone()))
            .collect();
        if self.field_columns != columns {
            self.field_columns = columns;
            self.fields_dirty = true;
        }
    }

    /// The pinned columns in the order shown: the user's pins, else the time column (a
    /// log format's time field, else the first of `fields::TIME_KEYS` shown) when
    /// `pin_time_default`.
    pub fn pinned_columns(&self) -> Vec<String> {
        let shown = self.field_columns();
        match &self.pinned_columns {
            Some(pins) => shown.into_iter().filter(|k| pins.contains(k)).collect(),
            None if self.pin_time_default => {
                let format_time = match self.field_parser.as_deref() {
                    Some(FieldParser::Format(f)) => Some(f.spec.timestamp_field.as_str()),
                    _ => None,
                };
                format_time
                    .into_iter()
                    .chain(crate::fields::TIME_KEYS)
                    .find(|k| shown.iter().any(|s| s == k))
                    .map(|k| vec![k.to_string()])
                    .unwrap_or_default()
            }
            None => Vec::new(),
        }
    }

    /// The pins the user chose; `None` while they are the default.
    pub fn chosen_pins(&self) -> Option<&[String]> {
        self.pinned_columns.as_deref()
    }

    /// Sets the pins (`None`: back to the default).
    pub fn set_pinned_columns(&mut self, pins: Option<Vec<String>>) {
        if self.pinned_columns != pins {
            self.pinned_columns = pins;
            self.fields_dirty = true;
        }
    }

    /// Pins or unpins the column `key`.
    pub fn pin_column(&mut self, key: &str, on: bool) {
        let mut pins = self.pinned_columns();
        pins.retain(|k| k != key);
        if on {
            pins.push(key.to_string());
        }
        self.set_pinned_columns(Some(pins));
    }

    /// The columns in the order the column view draws them, the pinned ones first, and
    /// how many are pinned.
    pub fn drawn_field_columns(&self) -> (Vec<String>, usize) {
        let pins = self.pinned_columns();
        let mut keys = pins.clone();
        keys.extend(
            self.field_columns()
                .into_iter()
                .filter(|k| !pins.contains(k)),
        );
        (keys, pins.len())
    }

    /// Width of the column `key` in character cells: the user's, else the suggested one.
    pub fn field_width(&self, key: &str) -> u16 {
        self.field_widths
            .get(key)
            .copied()
            .unwrap_or_else(|| self.field_catalogue.suggested_width(key))
    }

    /// The widths the user set, by key.
    pub fn field_widths(&self) -> &BTreeMap<String, u16> {
        &self.field_widths
    }

    pub fn set_field_width(&mut self, key: &str, cells: u16) {
        let cells = cells.clamp(crate::fields::MIN_WIDTH, crate::fields::MAX_WIDTH);
        if self.field_widths.get(key) != Some(&cells) {
            self.field_widths.insert(key.to_string(), cells);
            self.fields_dirty = true;
        }
    }

    /// Back to the default columns and widths.
    pub fn reset_field_columns(&mut self) {
        if !self.field_columns.is_empty()
            || !self.field_widths.is_empty()
            || self.pinned_columns.is_some()
        {
            self.field_columns.clear();
            self.field_widths.clear();
            self.pinned_columns = None;
            self.fields_dirty = true;
        }
    }

    pub fn field_catalogue(&self) -> &FieldCatalogue {
        &self.field_catalogue
    }

    /// Parsed fields of line `idx`, whose text is `text`, from the row cache or scanned
    /// now (the keys found join the catalogue). `None` without a parser.
    pub fn row_fields(&mut self, idx: usize, text: &str) -> Option<Arc<RowFields>> {
        let parser = self.field_parser.clone()?;
        let key = (
            self.reload_generation,
            self.buffer_generation,
            self.parser_generation,
        );
        if let Some(row) = self.field_rows.get(key, idx) {
            return Some(row);
        }
        let text = self.record_text(idx, text).into_owned();
        let row = Arc::new(crate::fields::row_fields(
            &parser,
            &text,
            &mut self.field_spans,
        ));
        for (field, value) in &row.fields {
            if !self.field_catalogue.contains(field) {
                self.field_catalogue
                    .note(field, value.chars().count(), false);
            }
        }
        self.field_rows.put(idx, row.clone());
        Some(row)
    }

    /// Auto detection of the field parser over the first lines (see `fields::detect`):
    /// once when the stream has lines, and once more when a stream that had fewer than
    /// `fields::DETECT_LINES` reaches them. A no-op when the parser is forced.
    pub fn detect_fields(&mut self) {
        use crate::fields::DETECT_LINES;
        self.sample_field_catalogue();
        if !self.field_detecting() || self.index_pending {
            return;
        }
        let total = self.total_lines();
        let due = match self.field_detected_at {
            None => total > 0,
            Some(n) => n < DETECT_LINES && total >= DETECT_LINES,
        };
        if !due {
            return;
        }
        let sample = self.field_sample();
        self.field_detected_at = Some(total);
        let refs: Vec<&str> = sample.iter().map(String::as_str).collect();
        let file = self.current_file.as_ref().unwrap_or(&self.path);
        let file_name = file.file_name().and_then(|n| n.to_str());
        // User formats first (the file name's own before the others), then JSON, logfmt
        // and tables.
        let format = crate::log_format::detect(&crate::log_format::library(), file_name, &refs);
        let found = format
            .map(|f| ParserChoice::Format(f.name().to_string()))
            .or_else(|| crate::fields::detect(refs.iter().copied()))
            .or_else(|| {
                let ext = file
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(str::to_ascii_lowercase);
                crate::fields::detect_table(&refs, ext.as_deref())
            });
        let same_kind = match (&found, self.field_parser.as_deref()) {
            (None, None)
            | (Some(ParserChoice::Json), Some(FieldParser::Json))
            | (Some(ParserChoice::Logfmt), Some(FieldParser::Logfmt)) => true,
            (Some(ParserChoice::Format(name)), Some(FieldParser::Format(f))) => f.name() == name,
            (Some(ParserChoice::Delimited { sep, header }), Some(FieldParser::Delimited(d))) => {
                d.sep == *sep && d.header_line.is_some() == *header
            }
            _ => false,
        };
        if !same_kind {
            let first = self.first_record_line();
            let parser = found
                .as_ref()
                .and_then(|c| c.build_for(first.as_deref()).ok().flatten());
            self.set_field_parser(parser);
        }
        self.field_auto = found;
    }

    /// The first non-blank line of the stream: a CSV header names the columns.
    fn first_record_line(&self) -> Option<String> {
        (0..self.total_lines().min(16))
            .filter_map(|i| self.get_line(i))
            .find(|l| !l.trim().is_empty())
            .map(|l| l.into_owned())
    }

    pub fn poll_updates(&mut self) {
        self.poll_context_rebuild();
        if !self.named.is_empty() {
            let mut named = std::mem::take(&mut self.named);
            named.poll(self);
            self.named = named;
        }
        self.drain_job();
        self.poll_stats();
        self.poll_operations();
        self.poll_patterns();
        self.poll_explain();
        self.poll_plots();
        self.poll_query();
        self.land_open_line();
        // A live time window slides with the clock.
        if self.time_window_live() && self.live_checked_at.elapsed() >= LIVE_WINDOW_PERIOD {
            self.live_checked_at = Instant::now();
            let now = self.now_on_display_clock();
            self.slide_live_window_at(now);
        }
        // An automatic-bookmark scan displaced by another job, or waiting for the index.
        self.run_auto_scan_if_due();
        self.detect_fields();
        self.scan_records();
        if !self.is_watching {
            return;
        }
        // A decompression job appended to the spool: index it without waiting for the
        // watcher or the size check.
        let mut needs_refresh = self
            .compressed
            .as_ref()
            .is_some_and(|c| c.has_unindexed(self.file_size));
        // Standard input and system sources: the same, and a spool restarted at its limit
        // rebuilds first.
        if self.piped().is_some() {
            self.poll_stdin_restart();
            needs_refresh |= self
                .piped()
                .is_some_and(|s| s.has_unindexed(self.file_size));
        }

        // Drain filesystem watcher events (the file, or the directory of a pattern stream)
        while let Ok(event_res) = self.rx.try_recv() {
            if let Ok(event) = event_res {
                if event.kind.is_modify() || event.kind.is_create() {
                    needs_refresh = true;
                }
                if event.kind.is_create()
                    || matches!(
                        event.kind,
                        notify::EventKind::Modify(notify::event::ModifyKind::Name(_))
                    )
                {
                    self.folder_dirty = true;
                }
            }
        }

        // Pattern stream: look for a newer match on directory activity and every 2 s; a
        // recursive one, whose walk costs more, on a file appearing in the folder (at most
        // every 2 s) and every 10 s.
        let scan_due = match &self.folder {
            None => false,
            Some(spec) if spec.recursive => {
                let since = self.last_pattern_scan.elapsed();
                (self.folder_dirty && since >= self.pattern_scan_interval)
                    || since >= self.pattern_scan_interval * RECURSIVE_SCAN_FACTOR
            }
            Some(_) => {
                needs_refresh || self.last_pattern_scan.elapsed() >= self.pattern_scan_interval
            }
        };
        if scan_due && self.rescan_pattern() {
            // The switch rebuilt everything from the new file.
            needs_refresh = false;
        }

        // Periodic size check (handles network drives, atomic saves, and Windows handle caches)
        let do_size_check = needs_refresh
            || self.size_check_interval.is_zero()
            || (self.is_pattern() && self.pattern_scan_interval.is_zero())
            || self.last_size_check.elapsed() >= self.size_check_interval;
        if do_size_check {
            self.last_size_check = Instant::now();
            if let Some(current) = &self.current_file {
                let found = std::fs::metadata(current);
                // Removed, as opposed to unreadable for a moment (a locked file).
                self.file_removed = matches!(&found, Err(e) if e.kind() == std::io::ErrorKind::NotFound)
                    && self.piped().is_none();
                if let Ok(metadata) = found {
                    let current_len = metadata.len();
                    if current_len != self.file_size
                        || metadata.modified().ok() != self.last_modified
                        || !self.source.is_same_file_as_path()
                    {
                        needs_refresh = true;
                    }
                }
            } else {
                needs_refresh = false;
            }
        }

        if needs_refresh {
            self.refresh_file();
        }
        if self.compressed.is_some() {
            self.poll_compressed();
        }
        if self.piped().is_some() {
            self.poll_stdin_end();
        }
        if self.system.is_some() {
            self.poll_system_exit();
        }
        if self.plugin.is_some() {
            self.poll_plugin();
        }

        // Update throughput measurement once every 500ms
        let elapsed = self.last_read_time.elapsed().as_secs_f64();
        if elapsed >= 0.5 {
            self.throughput_bps = (self.bytes_read_since_tick as f64) / elapsed;
            self.bytes_read_since_tick = 0;
            self.last_read_time = Instant::now();
        }
    }

    fn refresh_file(&mut self) {
        let Some(current) = self.current_file.clone() else {
            return;
        };
        let Ok(metadata) = std::fs::metadata(&current) else {
            return;
        };
        let new_size = metadata.len();
        let new_modified = metadata.modified().ok();

        if new_size < self.file_size {
            // Truncated or rotated: start over and give the memory back.
            self.reload_from_start(new_size, new_modified);
            return;
        }

        if new_size > self.file_size {
            // If the underlying handle points to a replaced file (e.g. atomic save by an editor)
            // or does not yet reflect the new size, reopen to obtain the live file handle.
            if !self.source.is_same_file_as_path()
                || self.source.handle_len().unwrap_or(0) < new_size
            {
                let _ = self.source.reopen();
            }

            let prev_lines_count = self.line_offsets.len();
            let added_bytes = new_size - self.file_size;
            self.bytes_read_since_tick += added_bytes;

            // Opened empty: the first sample decides the encoding and the view; the index
            // is rebuilt when they change, else the append goes on as usual.
            if self.encoding_pending && new_size >= ENCODING_SAMPLE_BYTES {
                self.encoding_pending = false;
                self.source.set_len(new_size);
                let before = (self.encoding, self.view_mode);
                self.redetect_encoding();
                if (self.encoding, self.view_mode) != before {
                    // The bytes are the appended ones, read in the right encoding: all of
                    // them are still examined for colour codes.
                    self.redecode_from_start(new_size, new_modified);
                    return;
                }
            }

            // A file reset and regrown past its old size can keep the same header (same log
            // format): the fingerprints of the head and of the old end tell a rewrite apart
            // from an append.
            if !self.fingerprints_match() {
                self.reload_from_start(new_size, new_modified);
                return;
            }

            self.file_size = new_size;
            self.last_modified = new_modified;
            self.source.set_len(new_size);
            self.has_new_data = true;
            if self.view_mode == ViewMode::Markdown && self.markdown_too_large() {
                self.view_mode = ViewMode::Text;
            }
            if self.index_pending {
                // The index job covers the old range; the rest is indexed when it ends.
                return;
            }
            // On a pure append every previously complete line is unchanged; the last line
            // may have been partial, so it is re-evaluated together with the new ones.
            self.rebuild_line_index_from(prev_lines_count.saturating_sub(1));
            self.update_tail_fingerprint();
            self.check_sound_alerts(prev_lines_count);
            self.collect_tool_hits(prev_lines_count);
            self.collect_notify_hits(prev_lines_count);
            // The previously last line may have been partial: it is matched again.
            self.collect_auto_bookmarks(prev_lines_count.saturating_sub(1));
            self.note_unseen(prev_lines_count);
            return;
        }

        // In-place modification where size remains identical but timestamp changed or file was replaced
        if new_modified != self.last_modified || !self.source.is_same_file_as_path() {
            self.reload_from_start(new_size, new_modified);
        }
    }

    /// Rebuilds from byte 0 after the file was restarted from empty (a standard-input
    /// spool at its limit), whatever size it has grown back to since.
    pub(crate) fn restart_from_empty(&mut self) {
        let (size, modified) = self
            .current_file
            .as_ref()
            .and_then(|f| std::fs::metadata(f).ok())
            .map(|m| (m.len(), m.modified().ok()))
            .unwrap_or((0, None));
        self.reload_from_start(size, modified);
    }

    /// Full reload after a truncation, rotation or in-place rewrite: reopens the handle,
    /// drops the cache and the index, and rebuilds from byte 0.
    fn reload_from_start(&mut self, new_size: u64, new_modified: Option<std::time::SystemTime>) {
        // New content read from the start: only its head is sampled for colour codes.
        self.ansi_head_end = new_size;
        self.redecode_from_start(new_size, new_modified);
    }

    /// `reload_from_start` keeping the extent of the head sampled for colour codes.
    fn redecode_from_start(&mut self, new_size: u64, new_modified: Option<std::time::SystemTime>) {
        self.file_size = new_size;
        self.last_modified = new_modified;
        self.max_line_bytes = 0;
        self.max_detected_width = 0.0;
        self.selection_token = None;
        self.rule_seek = None;
        if self.source.reopen().is_err() {
            self.source.clear();
        }
        self.source.set_len(new_size);
        self.has_new_data = true;
        self.rebuild_line_index();
        self.update_fingerprints();
        if self.view_mode == ViewMode::Markdown && self.markdown_too_large() {
            self.view_mode = ViewMode::Text;
        }
    }

    /// Bytes before `end` used to recognise the file across polls (at most 64).
    fn fingerprint_window(&self, end: u64) -> (u64, Vec<u8>) {
        let len = end.min(FINGERPRINT_LEN as u64) as usize;
        let start = end - len as u64;
        let mut buf = vec![0u8; len];
        match self.source.read_direct(start, &mut buf) {
            Ok(n) => {
                buf.truncate(n);
                (start, buf)
            }
            Err(_) => (start, Vec::new()),
        }
    }

    fn update_fingerprints(&mut self) {
        self.head_fingerprint = self
            .fingerprint_window(self.file_size.min(FINGERPRINT_LEN as u64))
            .1;
        self.update_tail_fingerprint();
    }

    fn update_tail_fingerprint(&mut self) {
        self.tail_fingerprint = self.fingerprint_window(self.file_size);
    }

    /// True when the file still starts with the remembered head and still holds the
    /// remembered bytes where the indexed data ended.
    fn fingerprints_match(&self) -> bool {
        if !self.head_fingerprint.is_empty() {
            let mut buf = vec![0u8; self.head_fingerprint.len()];
            match self.source.read_direct(0, &mut buf) {
                Ok(n) if n == buf.len() && buf == self.head_fingerprint => {}
                _ => return false,
            }
        }
        let (start, bytes) = &self.tail_fingerprint;
        if !bytes.is_empty() {
            let mut buf = vec![0u8; bytes.len()];
            match self.source.read_direct(*start, &mut buf) {
                Ok(n) if n == buf.len() && &buf == bytes => {}
                _ => return false,
            }
        }
        true
    }

    /// Length of the byte-order mark for the current encoding, read from the file.
    fn bom_len(&self) -> u64 {
        let head = self.source.read_to_vec(0, 3);
        match self.encoding {
            FileEncoding::Utf8 if head.starts_with(&[0xEF, 0xBB, 0xBF]) => 3,
            FileEncoding::UnicodeLe if head.starts_with(&[0xFF, 0xFE]) => 2,
            FileEncoding::UnicodeBe if head.starts_with(&[0xFE, 0xFF]) => 2,
            _ => 0,
        }
    }

    /// Queues a sound for the front end: the search wrap-around beep, a rule's sound
    /// alert. The engine plays nothing itself; the GUI plays the preset and the terminal
    /// rings its bell. A queue nobody drains stops at `MAX_PENDING_SOUNDS`.
    fn queue_sound(&mut self, preset: SoundAlertPreset) {
        if preset != SoundAlertPreset::None && self.pending_sounds.len() < MAX_PENDING_SOUNDS {
            self.pending_sounds.push(preset);
        }
    }

    /// The sounds queued since the last call, oldest first.
    pub fn take_sounds(&mut self) -> Vec<SoundAlertPreset> {
        std::mem::take(&mut self.pending_sounds)
    }

    pub fn check_sound_alerts(&mut self, start_idx: usize) {
        if self.last_sound_alert_time.elapsed().as_millis() < 250 {
            return;
        }
        let total = self.line_offsets.len();
        if start_idx >= total {
            return;
        }

        for idx in start_idx..total {
            if let Some(line) = self.get_line(idx) {
                for ch in &self.compiled_highlights {
                    if ch.enabled && ch.sound_alert != SoundAlertPreset::None && ch.is_match(&line)
                    {
                        let preset = ch.sound_alert;
                        self.queue_sound(preset);
                        self.last_sound_alert_time = Instant::now();
                        self.sound_alerts += 1;
                        return;
                    }
                }
            }
        }
    }

    /// Queues `(rule pattern, line index)` for every appended line from `start_idx` that
    /// matches a rule with an external tool bound to it (see `tool_bound_rules`). The app
    /// drains the queue each frame and runs the tools through the throttled runner.
    pub fn collect_tool_hits(&mut self, start_idx: usize) {
        if self.tool_bound_rules.is_empty() {
            return;
        }
        let total = self.line_offsets.len();
        let mut hits = Vec::new();
        for idx in start_idx..total {
            if self.pending_tool_hits.len() + hits.len() >= MAX_PENDING_TOOL_HITS {
                break;
            }
            let Some(line) = self.get_line(idx) else {
                continue;
            };
            for ch in &self.compiled_highlights {
                if !ch.enabled || !self.tool_bound_rules.contains(&ch.pattern) {
                    continue;
                }
                if ch.is_match(&line) {
                    hits.push((ch.pattern.clone(), idx));
                }
            }
        }
        self.pending_tool_hits.extend(hits);
    }

    /// Queues the appended lines from `start_idx` that an enabled rule with "Notify"
    /// matches (never the lines read at open, reload or restore: only appends call it).
    pub fn collect_notify_hits(&mut self, start_idx: usize) {
        if !self
            .compiled_highlights
            .iter()
            .any(|c| c.enabled && c.notify)
        {
            return;
        }
        let total = self.line_offsets.len();
        let room = MAX_PENDING_NOTIFY_HITS.saturating_sub(self.pending_notify_hits.len());
        let mut hits = Vec::new();
        let mut overflow = 0;
        for idx in start_idx..total {
            let Some(line) = self.get_line(idx) else {
                continue;
            };
            for ch in &self.compiled_highlights {
                if !ch.enabled || !ch.notify || !ch.is_match(&line) {
                    continue;
                }
                if hits.len() >= room {
                    overflow += 1;
                } else {
                    hits.push(crate::notifications::Hit {
                        rule: ch.pattern.clone(),
                        line: idx,
                        text: crate::notifications::short_text(&line),
                    });
                }
            }
        }
        self.pending_notify_hits.extend(hits);
        self.notify_overflow += overflow;
    }

    /// Row an external tool or a stream-menu action applies to: the last clicked row of
    /// the selection, else the current search hit, else the last line.
    pub fn current_row(&self) -> Option<usize> {
        if let Some(anchor) = self.selection_anchor.filter(|a| self.selection.contains(a)) {
            return Some(anchor);
        }
        if let Some(last) = self.selection.iter().next_back() {
            return Some(*last);
        }
        if let Some(hit) = self.current_search_line() {
            return Some(hit);
        }
        self.line_offsets.len().checked_sub(1)
    }

    pub fn total_lines(&self) -> usize {
        self.line_offsets.len()
    }

    /// The line number shown for line `idx`: the source's for a derived stream (1-based).
    pub fn shown_line_number(&self, idx: usize) -> usize {
        if let Some((_, line)) = self.merged.as_ref().and_then(|m| m.source_of(idx)) {
            return line + 1;
        }
        self.derived
            .as_ref()
            .and_then(|d| d.source_line(idx))
            .unwrap_or(idx)
            + 1
    }

    /// Whether the last line ends with a newline (an unterminated one may still grow).
    pub fn last_line_complete(&self) -> bool {
        let len = self.source.len();
        let newline: &[u8] = match self.encoding {
            FileEncoding::UnicodeLe => b"\n\0",
            FileEncoding::UnicodeBe => b"\0\n",
            _ => b"\n",
        };
        let n = newline.len() as u64;
        len == 0
            || (len >= n
                && self
                    .source
                    .read_with(len - n, newline.len(), |b| b == newline)
                    .unwrap_or(false))
    }

    /// Start offset, byte length to read (capped at `MAX_LINE_BYTES`) and truncation flag
    /// of line `idx`.
    fn line_span(&self, idx: usize) -> Option<(u64, usize, bool)> {
        if idx >= self.line_offsets.len() {
            return None;
        }
        let start = self.line_offsets[idx];
        let next_start = if idx + 1 < self.line_offsets.len() {
            self.line_offsets[idx + 1]
        } else {
            self.source.len()
        };
        if start > next_start {
            return None;
        }
        let raw_len = (next_start - start) as usize;
        Some(if raw_len > MAX_LINE_BYTES {
            (start, MAX_LINE_BYTES, true)
        } else {
            (start, raw_len, false)
        })
    }

    /// The bytes of line `idx` as the file holds them, line break excluded; `None` for a
    /// line cut at `MAX_LINE_BYTES`.
    pub(crate) fn raw_line(&self, idx: usize) -> Option<Vec<u8>> {
        let (start, len, cut) = self.line_span(idx)?;
        if cut {
            return None;
        }
        let mut bytes = self.source.read_with(start, len, <[u8]>::to_vec)?;
        while matches!(bytes.last(), Some(b'\n' | b'\r')) {
            bytes.pop();
        }
        Some(bytes)
    }

    /// The line holding byte `offset` of the file (the last line past the end).
    pub fn line_of_offset(&self, offset: u64) -> usize {
        self.line_offsets
            .partition_point(|&o| o <= offset)
            .saturating_sub(1)
    }

    /// The text of line `idx`, the one every text feature uses: without its escape
    /// sequences in render and strip modes, as stored in raw mode.
    pub fn get_line(&self, idx: usize) -> Option<Cow<'_, str>> {
        let (start, len, truncated) = self.line_span(idx)?;
        let encoding = self.encoding;
        let strip = self.strips_ansi();
        self.source.read_with(start, len, |bytes| {
            Cow::Owned(decode_line_ansi(bytes, encoding, truncated, strip))
        })
    }

    /// Line `idx` for the text view: `get_line` plus, in render mode, the SGR style runs
    /// of the line, and in raw mode whether it holds `ESC` bytes to draw as `␛`.
    pub fn get_row(&self, idx: usize) -> Option<RowText> {
        let (start, len, truncated) = self.line_span(idx)?;
        let encoding = self.encoding;
        let mode = self.ansi_effective();
        self.source.read_with(start, len, |bytes| {
            let text = decode_content(bytes, encoding, truncated);
            let escaped = crate::ansi::has_escape(text.as_bytes());
            let (mut line, ansi, visible_escapes) = match mode {
                AnsiMode::Render if escaped => {
                    let (line, runs) = crate::ansi::strip_and_style(&text);
                    (line, runs, false)
                }
                AnsiMode::Strip if escaped => (crate::ansi::strip_owned(text), Vec::new(), false),
                AnsiMode::Raw => (text, Vec::new(), escaped),
                _ => (text, Vec::new(), false),
            };
            if truncated {
                line.push_str(TRUNCATED_LINE_MARKER);
            }
            RowText {
                line,
                ansi,
                visible_escapes,
            }
        })
    }

    pub fn matches_filter(&self, line: &str) -> bool {
        self.filter.matches(line)
    }

    /// Whole-row style of the first enabled rule matching `line`; captures-only rules
    /// never colour a whole row (see `match_highlight_spans`).
    pub fn match_highlight(&self, line: &str) -> Option<HighlightStyle> {
        for ch in &self.compiled_highlights {
            if !ch.enabled || ch.captures_only {
                continue;
            }
            if ch.is_match(line) {
                return Some(ch.style);
            }
        }
        None
    }

    pub fn set_quick_labels(&mut self, labels: &[QuickLabel]) {
        self.global_labels = labels.to_vec();
        self.refresh_labels();
    }

    /// The quick labels the app set (the kept searches are not among them).
    pub fn quick_labels(&self) -> Vec<QuickLabel> {
        self.global_labels.clone()
    }

    /// The labels highlighted: the app's, then the kept searches in their colours.
    fn refresh_labels(&mut self) {
        let named = self.named.list.iter().map(|n| QuickLabel {
            text: n.query.clone(),
            color: n.color,
        });
        self.quick_labels = self
            .global_labels
            .iter()
            .cloned()
            .chain(named)
            .map(|l| {
                let lower = l.text.to_lowercase();
                (l, lower)
            })
            .collect();
    }

    /// Keeps `query` as a named search of this stream (highlighted in the colour returned,
    /// walked with `next_named`).
    pub fn keep_search(&mut self, query: &str) -> Result<u8, crate::named_search::KeepError> {
        let color = self.named.keep(query)?;
        self.refresh_labels();
        Ok(color)
    }

    pub fn remove_named(&mut self, i: usize) {
        self.named.remove(i);
        self.refresh_labels();
    }

    /// Puts back the kept searches saved for the stream.
    pub fn restore_named(&mut self, saved: &[(u8, String)]) {
        self.named.restore(saved);
        self.refresh_labels();
    }

    /// The next (`forward`) or previous hit of the kept searches (the focused one, else
    /// all) from line `from`, scrolled to; the line and the search, `None` without hits.
    pub fn next_named(&mut self, from: usize, forward: bool) -> Option<(usize, usize)> {
        let (line, i) = self.named.next_hit(from, forward)?;
        self.follow_tail = false;
        self.reveal_line(line);
        self.scroll_to_line = Some(line);
        Some((line, i))
    }

    /// Token kinds of the automatic highlighting (`TokenKinds::NONE` while it is off),
    /// pushed by the app from the settings.
    pub fn set_auto_tokens(&mut self, kinds: TokenKinds) {
        self.auto_tokens = kinds;
    }

    pub fn auto_tokens(&self) -> TokenKinds {
        self.auto_tokens
    }

    /// True when rows need the span path: an enabled captures-only regex rule, a quick
    /// label or the automatic highlighting exists. Otherwise the renderer keeps the
    /// whole-row `match_highlight`.
    pub fn has_span_rules(&self) -> bool {
        !self.quick_labels.is_empty()
            || !self.auto_tokens.is_empty()
            || self
                .compiled_highlights
                .iter()
                .any(|ch| ch.enabled && ch.captures_only && ch.regex.is_some())
    }

    /// Span evaluation of a row, top-down like `match_highlight`, first rule winning per
    /// byte: a captures-only rule claims its captured groups (the whole match when the
    /// pattern has no group); a whole-row rule claims every byte still free and ends the
    /// walk (`rest`); quick labels come after the rules and claim what is left. Spans are
    /// returned sorted, non-overlapping and capped at `MAX_ROW_SPANS`.
    pub fn match_highlight_spans(&self, line: &str) -> SpanHighlight {
        self.match_highlight_spans_with(line, &[])
    }

    /// Span evaluation of a row of the text view: `match_highlight_spans` plus, in render
    /// mode, the row's ANSI colours in the bytes still free (see `match_highlight_spans_with`).
    pub fn match_row_spans(&self, row: &RowText) -> SpanHighlight {
        self.match_highlight_spans_with(&row.line, &row.ansi)
    }

    /// `match_highlight_spans` with the ANSI style runs of the line and the automatic
    /// tokens ranked last: user rules, then quick labels, then the ANSI colours, then the
    /// automatic tokens claim the bytes left, all within the budget of `MAX_ROW_SPANS`. A
    /// whole-row rule leaves nothing to the ANSI colours and the tokens.
    pub fn match_highlight_spans_with(&self, line: &str, ansi: &[StyleRun]) -> SpanHighlight {
        highlight_spans(
            &self.compiled_highlights,
            &self.quick_labels,
            line,
            ansi,
            self.auto_tokens,
        )
    }

    /// Whether `line` carries a JSON payload: an object or array, or an object after a
    /// leading timestamp (`json_tree::payload_start`).
    pub fn is_json_line(line: &str) -> bool {
        crate::json_tree::is_json_line(line)
    }

    /// The tree of the JSON payload of `line` (its text `text`), read on first use and
    /// kept for the expanded rows, at most `JSON_TREES_KEPT` of them.
    pub fn json_tree(&self, line: usize, text: &str) -> Arc<JsonTreeResult> {
        let mut trees = self.json_trees.borrow_mut();
        if let Some(tree) = trees.get(&line) {
            return tree.clone();
        }
        if trees.len() >= JSON_TREES_KEPT {
            trees.retain(|l, _| self.expanded_json_lines.contains(l));
            if trees.len() >= JSON_TREES_KEPT {
                trees.clear();
            }
        }
        let tree = Arc::new(crate::json_tree::Tree::of_line(text));
        trees.insert(line, tree.clone());
        tree
    }

    /// The open nodes of `line`'s tree: the first level until the user changes them.
    pub fn json_open_nodes(&self, line: usize, tree: &JsonTreeResult) -> HashSet<usize> {
        match (self.json_open.get(&line), tree) {
            (Some(open), _) => open.clone(),
            (None, Ok(tree)) => tree.default_open(),
            (None, Err(_)) => HashSet::new(),
        }
    }

    /// Applies a fold action to `line`'s tree.
    pub fn json_fold(&mut self, line: usize, action: crate::json_tree::Fold) -> bool {
        let tree = self.json_trees.borrow().get(&line).cloned();
        let Some(Ok(tree)) = tree.as_deref() else {
            return false;
        };
        let mut open = self
            .json_open
            .get(&line)
            .cloned()
            .unwrap_or_else(|| tree.default_open());
        let cut = tree.fold(&mut open, action);
        self.json_open.insert(line, open);
        cut
    }

    pub fn is_stacktrace_continuation(line: &str) -> bool {
        let trimmed = line.trim_start();
        line.starts_with("  ")
            || line.starts_with('\t')
            || trimmed.starts_with("at ")
            || trimmed.starts_with("Caused by:")
            || trimmed.starts_with("File \"")
            || trimmed.starts_with("Traceback ")
            || trimmed.starts_with("goroutine ")
    }

    pub fn is_filter_active(&self) -> bool {
        !self.hidden.is_empty()
            || (!self.filter_expr_mode && self.include_terms.iter().any(|t| !t.is_empty()))
            || self.filter.expr.is_some()
            || self.exclude_terms.iter().any(|t| !t.is_empty())
            || self.global_filter.is_some()
            || self.min_level != LogLevel::Unknown
            || self.time_from.is_some()
            || self.time_to.is_some()
            || self.filter.patterns.is_some()
    }

    pub fn recompute_filtered_lines(&mut self) {
        self.refresh_derived_state_from(0);
    }

    /// Recomputes filter visibility and search matches for lines `>= unchanged_lines`,
    /// keeping the already-computed state for the lines before it.
    fn refresh_derived_state_from(&mut self, unchanged_lines: usize) {
        self.recompute_filtered_lines_from(unchanged_lines);
        self.refresh_search_from(unchanged_lines);
        self.update_collapse();
    }

    /// Postpones a filter refresh from `start` until the running scan ends.
    fn defer_filter(&mut self, start: usize) {
        if start == 0 {
            self.pending_filter = true;
        } else {
            self.pending_refresh_from =
                Some(self.pending_refresh_from.map_or(start, |p| p.min(start)));
        }
    }

    /// Whether a running timestamp scan holds back filter and search scans: it does while
    /// a time window is set or waits for it, because their result depends on the cache.
    /// Otherwise a filter or search takes over and the timing resumes afterwards.
    fn timestamps_hold_scans(&self) -> bool {
        self.job
            .as_ref()
            .map(|j| j.kind == ScanKind::Timestamps)
            .unwrap_or(false)
            && (self.is_time_filtered() || self.pending_window.is_some())
    }

    fn recompute_filtered_lines_from(&mut self, start: usize) {
        if start == 0 {
            // A new view: the statistics count it again, the patterns are learnt again.
            self.restart_stats();
            self.restart_operations();
            self.restart_patterns(false);
            self.restart_plots();
        }
        self.filter_generation = self.filter_generation.wrapping_add(1);
        // The groups stand on the visible lines: from `start` they are formed again (and
        // from `N` lines before it with context lines: a new match shows those too).
        self.mark_collapse_dirty(self.context_start(start));
        if !self.is_filter_active() {
            self.clear_filtered();
            return;
        }
        if self.index_pending {
            self.pending_filter = true;
            return;
        }
        if self.job.is_some() && start > 0 {
            // A scan is running: refresh the appended tail once it ends.
            self.pending_refresh_from =
                Some(self.pending_refresh_from.map_or(start, |p| p.min(start)));
            return;
        }
        let total = self.total_lines();
        let start = start.min(total);
        if self.is_time_filtered() && self.timestamps.len() < total {
            // The window reads the timestamp cache, and a line not timed yet would be
            // hidden for no reason: filter once the timing is done.
            self.request_timestamps();
            if self.timestamps.len() < total {
                self.defer_filter(start);
                return;
            }
        }
        if start == 0 && self.source.len() > self.job_threshold_bytes {
            if self.timestamps_hold_scans() {
                self.pending_filter = true;
                return;
            }
            // Full recomputation of a large file: worker thread, results stream in. The
            // job filters text and level; the time window is applied to its batches, by
            // index, when they are drained (see `drain_job`).
            self.clear_filtered();
            if !self.last_searched_query.is_empty() {
                self.pending_search = true;
            }
            self.start_job(JobSpec::Filter(self.filter.clone()), 0);
            return;
        }
        if start == 0 {
            self.clear_filtered();
        } else {
            let keep = self.filtered_lines.partition_point(|&idx| idx < start);
            self.truncate_filtered(keep);
        }
        let mut fresh = Vec::new();
        // Continuation lines of a stack trace follow their parent's visibility.
        let mut parent_visible = self.parent_visible_before(start);
        self.scan_lines(start, total, |idx, line| {
            let (visible, next) = self.filter.visible_in_sequence(line, parent_visible);
            parent_visible = next;
            // The time window and the hidden lines are applied by index, on top of the text
            // and level filters: a continuation line inherits the entry's time, so it
            // travels with it.
            if visible && self.in_time_range(idx) && !self.is_hidden(idx) {
                fresh.push(idx);
            }
            true
        });
        self.extend_filtered(fresh);
    }

    /// Streams lines `[start, end)` from the file in 1 MB chunks and calls `f(idx, text)`
    /// for each one, borrowing the text from the chunk whenever the encoding allows it
    /// (UTF-8 without invalid sequences). `f` returns `false` to stop. This is the path for
    /// full scans (filters, search): no per-line allocation, no cache churn.
    fn scan_lines(&self, start: usize, end: usize, mut f: impl FnMut(usize, &str) -> bool) {
        let total = self.line_offsets.len();
        let end = end.min(total);
        if start >= end {
            return;
        }
        let file_len = self.source.len();
        let line_end = |i: usize| -> u64 {
            if i + 1 < total {
                self.line_offsets[i + 1]
            } else {
                file_len
            }
        };
        let strip = self.strips_ansi();
        let mut chunk = vec![0u8; SCAN_CHUNK];
        let mut strip_buf = String::new();
        let mut i = start;
        while i < end {
            let base = self.line_offsets[i];
            // Last line whose end fits in the chunk; at least one line (capped) per step.
            let limit = base.saturating_add(SCAN_CHUNK as u64);
            let mut k = self.line_offsets[i..end].partition_point(|&o| o <= limit) + i;
            // `k` is the first line starting past the limit; lines i..k start inside, but
            // the last of them may end past it: keep only lines that end within the chunk.
            while k > i + 1 && line_end(k - 1) > limit {
                k -= 1;
            }
            let read_end = if k > i + 1 || line_end(i) <= limit {
                line_end(k - 1)
            } else {
                // A single line longer than the chunk: read it capped, like `get_line`.
                base + (MAX_LINE_BYTES as u64).min(line_end(i) - base)
            };
            let want = ((read_end - base) as usize).min(chunk.len().max(MAX_LINE_BYTES));
            if chunk.len() < want {
                chunk.resize(want, 0);
            }
            let n = match self.source.read_direct(base, &mut chunk[..want]) {
                Ok(n) if n > 0 => n,
                _ => return,
            };
            for idx in i..k {
                let s = (self.line_offsets[idx] - base) as usize;
                let e = ((line_end(idx) - base) as usize).min(n);
                if s > n {
                    // The file shrank under the scan: stop, the poll will rebuild.
                    return;
                }
                let bytes = &chunk[s..e.max(s)];
                let truncated = (line_end(idx) - self.line_offsets[idx]) as usize > MAX_LINE_BYTES;
                let go_on = match self.encoding {
                    FileEncoding::Utf8 if !truncated => {
                        let content = &bytes[..trim_newline_1(bytes)];
                        match std::str::from_utf8(content) {
                            Ok(text) if strip => {
                                f(idx, crate::ansi::strip_to_buf(text, &mut strip_buf))
                            }
                            Ok(text) => f(idx, text),
                            Err(_) => {
                                let text = String::from_utf8_lossy(content);
                                if strip {
                                    f(idx, crate::ansi::strip_to_buf(&text, &mut strip_buf))
                                } else {
                                    f(idx, &text)
                                }
                            }
                        }
                    }
                    enc => f(idx, &decode_line_ansi(bytes, enc, truncated, strip)),
                };
                if !go_on {
                    return;
                }
            }
            i = k;
        }
    }

    /// Rows of the text view: the visible lines, less those hidden by collapsed groups.
    pub fn visible_line_count(&self) -> usize {
        let lines = self.visible_lines();
        if self.collapse_rows() {
            self.collapse.row_count(lines)
        } else {
            lines
        }
    }

    /// First line of row `visible_row` (the line shown on it).
    pub fn get_actual_line_idx(&self, visible_row: usize) -> Option<usize> {
        if self.collapse_rows() {
            if visible_row >= self.visible_line_count() {
                return None;
            }
            self.line_at(self.collapse.pos_of_row(visible_row))
        } else {
            self.line_at(visible_row)
        }
    }

    /// Row showing `line_idx`: for a line hidden in a collapsed group, the group's row.
    /// `None` when the filters hide the line.
    pub fn get_visible_row_of_line(&self, line_idx: usize) -> Option<usize> {
        let pos = self.pos_of_line(line_idx)?;
        if self.collapse_rows() {
            Some(self.collapse.row_of_pos(pos).0)
        } else {
            Some(pos)
        }
    }

    /// Row of `line`, or of the first visible line after it when the filters hide it
    /// (the row count past the last one).
    pub fn row_of_line_or_next(&self, line: usize) -> usize {
        let pos = self.rows_view().pos_of_line_or_next(line);
        if !self.collapse_rows() || pos >= self.visible_lines() {
            return pos.min(self.visible_line_count());
        }
        self.collapse.row_of_pos(pos).0
    }

    /// Visible position of `line`, or of the first visible line after it when the
    /// filters hide it (`visible_lines()` past the last one); collapse does not count.
    pub fn pos_of_line_or_next(&self, line: usize) -> usize {
        self.rows_view().pos_of_line_or_next(line)
    }

    /// Lines the filters leave visible (with their context lines), before any collapse.
    pub fn visible_lines(&self) -> usize {
        self.rows_view().len()
    }

    /// The line at visible position `pos` (its index among the visible lines).
    pub fn line_at(&self, pos: usize) -> Option<usize> {
        self.rows_view().line_at(pos)
    }

    /// Visible position of `line`, `None` when the filters hide it.
    fn pos_of_line(&self, line: usize) -> Option<usize> {
        self.rows_view().pos_of_line(line)
    }

    /// The lines the rows show: every line, the matches of the filters, or the matches
    /// with their context lines. "Show in context" shows every line.
    fn rows_view(&self) -> VisibleView<'_> {
        VisibleView {
            filtered: self.rows_filtered(),
            matches: &self.filtered_lines,
            context: &self.context_ranges,
            total: self.total_lines(),
        }
    }

    /// The lines of the filtered view, also while "Show in context" suspends it: what
    /// the collapse groups and the search are formed over.
    fn filtered_view(&self) -> VisibleView<'_> {
        VisibleView {
            filtered: self.is_filter_active(),
            matches: &self.filtered_lines,
            context: &self.context_ranges,
            total: self.total_lines(),
        }
    }

    // ----- Context lines around the matches -----

    /// Lines of context shown before and after each match (0 = off).
    pub fn context_lines(&self) -> u8 {
        self.context_lines
    }

    /// Whether the filtered view holds context lines: `N > 0` and a filter is active.
    fn has_context(&self) -> bool {
        self.context_ranges.is_active() && self.is_filter_active()
    }

    /// Whether the rows show context lines right now (not in "Show in context").
    pub fn shows_context_lines(&self) -> bool {
        self.context_ranges.is_active() && self.rows_filtered()
    }

    /// The context ranges the rows are mapped through, while they show context lines.
    pub fn shown_context_ranges(&self) -> Option<&ContextRanges> {
        self.shows_context_lines().then_some(&self.context_ranges)
    }

    /// Whether `line`, shown on a row, is a context line rather than a match.
    pub fn is_context_row(&self, line: usize) -> bool {
        self.shows_context_lines() && self.filtered_lines.binary_search(&line).is_err()
    }

    /// Lines hidden between row `row` and the row above it while context lines show
    /// (the separator the view draws), `None` when there are none.
    pub fn context_gap_above_row(&self, row: usize) -> Option<usize> {
        if !self.shows_context_lines() || row == 0 {
            return None;
        }
        let line = self.get_actual_line_idx(row)?;
        let (_, prev) = self.row_span(row - 1)?;
        line.checked_sub(prev + 1).filter(|&gap| gap > 0)
    }

    /// First line whose visible state can change when the matches change from `start`
    /// on: `N` lines earlier with context lines.
    fn context_start(&self, start: usize) -> usize {
        if self.has_context() {
            start.saturating_sub(self.context_ranges.n())
        } else {
            start
        }
    }

    /// Shows `n` lines (at most `MAX_CONTEXT_LINES`) before and after every match. The
    /// filter is not run again: the ranges are derived from the matches in one pass (on
    /// a worker above `BACKGROUND_REBUILD_MATCHES` matches), the groups and the search
    /// follow the new rows, and the line at the top of the view stays there.
    pub fn set_context_lines(&mut self, n: u8) {
        let n = n.min(MAX_CONTEXT_LINES);
        if n == self.context_lines {
            return;
        }
        self.context_lines = n;
        self.context_lines_dirty = true;
        // A build for the previous `N` stops (dropping it cancels the worker); its
        // snapshot is still a prefix of the matches and is reused.
        let snapshot = self.context_rebuild.take().map(|r| Arc::clone(&r.matches));
        if n > 0 && self.filtered_lines.len() > self.context_rebuild_threshold {
            let matches = snapshot
                .filter(|m| m.len() <= self.filtered_lines.len())
                .unwrap_or_else(|| Arc::from(self.filtered_lines.as_slice()));
            if self.spawn_context_rebuild(matches) {
                return;
            }
        }
        self.context_ranges = self.context_ranges_for(&self.filtered_lines);
        self.context_rows_changed();
    }

    /// The context ranges of `matches` for the stream's `N`, without its hidden lines.
    fn context_ranges_for(&self, matches: &[usize]) -> ContextRanges {
        let mut ranges = ContextRanges::new(self.context_lines as usize)
            .with_hidden(Arc::from(self.hidden.as_slice()));
        ranges.extend(matches);
        ranges
    }

    /// Builds the ranges for the current `N` over `matches` (a prefix of `filtered_lines`)
    /// on a worker thread; the current ranges stay in use until `poll_context_rebuild`
    /// takes the result. False when the thread could not be started.
    fn spawn_context_rebuild(&mut self, matches: Arc<[usize]>) -> bool {
        let n = self.context_lines as usize;
        let hidden: Arc<[(usize, usize)]> = Arc::from(self.hidden.as_slice());
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (tx, rx) = channel();
        let worker_matches = Arc::clone(&matches);
        let worker_cancel = Arc::clone(&cancel);
        let spawned = std::thread::Builder::new()
            .name("fasttail-context".into())
            .spawn(move || {
                let built =
                    ContextRanges::build_cancellable(n, hidden, &worker_matches, &worker_cancel);
                let _ = tx.send(built);
            });
        if spawned.is_err() {
            return false;
        }
        self.context_rebuild = Some(ContextRebuild {
            rx,
            covered: matches.len(),
            matches,
            cancel,
        });
        true
    }

    /// Takes the ranges a worker built for a new `N`, once they are ready.
    fn poll_context_rebuild(&mut self) {
        if std::mem::take(&mut self.context_rows_stale) {
            self.context_rows_changed();
        }
        let Some(rebuild) = self.context_rebuild.as_ref() else {
            return;
        };
        let (mut ranges, covered) = match rebuild.rx.try_recv() {
            Ok(Some(ranges)) => (ranges, rebuild.covered.min(self.filtered_lines.len())),
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            // The worker died: build here, from the first match.
            Ok(None) | Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                (self.context_ranges_for(&[]), 0)
            }
        };
        ranges.extend(&self.filtered_lines[covered..]);
        self.context_rebuild = None;
        self.context_ranges = ranges;
        self.context_rows_changed();
    }

    /// The context ranges changed as a whole: the rows, the groups formed over them and
    /// the search that covers them follow; the filter stays as it is.
    fn context_rows_changed(&mut self) {
        if !self.is_filter_active() {
            return;
        }
        let top = self.view_top_line;
        self.filter_generation = self.filter_generation.wrapping_add(1);
        self.mark_collapse_dirty(0);
        self.refresh_search_from(0);
        self.update_collapse();
        self.keep_top_line(top);
    }

    /// No match any more: the context ranges go with them.
    fn clear_filtered(&mut self) {
        self.filtered_lines = Vec::new();
        self.context_ranges = self.context_ranges_for(&[]);
        self.context_rebuild = None;
    }

    /// Keeps the first `keep` matches, and the context ranges they make. The ranges in
    /// use are cut like the matches; a build running for a new `N` goes on when it only
    /// read kept matches, and starts again on what is left otherwise.
    fn truncate_filtered(&mut self, keep: usize) {
        if keep >= self.filtered_lines.len() {
            return;
        }
        self.filtered_lines.truncate(keep);
        if self.context_ranges.has_hidden() {
            // Cut around hidden lines, the ranges cannot be shortened in place.
            self.context_ranges = self.context_ranges_for(&self.filtered_lines);
            return;
        }
        self.context_ranges
            .truncate_after(self.filtered_lines.last().copied());
        let covered = self.context_rebuild.as_ref().map(|r| r.covered);
        if covered.is_some_and(|covered| keep < covered) {
            self.context_rebuild = None;
            let matches = Arc::from(self.filtered_lines.as_slice());
            if !self.spawn_context_rebuild(matches) {
                // No thread: build here, and let the rows follow once the refresh that
                // is cutting the matches is over.
                self.context_ranges = self.context_ranges_for(&self.filtered_lines);
                self.context_rows_stale = true;
            }
        }
    }

    /// Adds matches found after every match so far; their context comes with them.
    fn extend_filtered(&mut self, lines: Vec<usize>) {
        self.context_ranges.extend(&lines);
        self.filtered_lines.extend(lines);
    }

    /// First and last line of row `row`: the same line, except on the last row a closed
    /// group shows, which also stands for the entries the group hides.
    pub fn row_span(&self, row: usize) -> Option<(usize, usize)> {
        let first = self.get_actual_line_idx(row)?;
        if !self.collapse_rows() {
            return Some((first, first));
        }
        let next = if row + 1 < self.visible_line_count() {
            self.collapse.pos_of_row(row + 1)
        } else {
            self.visible_lines()
        };
        Some((first, self.line_at(next - 1)?))
    }

    // ----- Collapse of repeated lines -----

    pub fn collapse_mode(&self) -> CollapseMode {
        self.collapse.mode
    }

    /// Chooses how repeated entries are collapsed. The groups are detected again from
    /// scratch, in the background on a large file, and no group stays expanded.
    pub fn set_collapse_mode(&mut self, mode: CollapseMode) {
        if self.collapse.mode == mode {
            return;
        }
        let top = self.view_top_line;
        self.collapse.mode = mode;
        self.collapse_mode_dirty = true;
        self.collapse.reset();
        self.collapse_after_job = None;
        if self
            .job
            .as_ref()
            .is_some_and(|j| j.kind == ScanKind::Collapse)
        {
            self.job = None;
        }
        self.collapse_dirty = mode.is_on().then_some(0);
        self.filter_generation = self.filter_generation.wrapping_add(1);
        self.update_collapse();
        self.keep_top_line(top);
        // A level scan displaced by a cancelled detection resumes.
        self.ensure_levels();
    }

    /// Whether the rows go through the groups: a mode is on and no line is shown in
    /// context, since the context view is the full log around one line, every line of it.
    fn collapse_rows(&self) -> bool {
        self.collapse.mode.is_on() && self.context.is_none()
    }

    /// The groups the rows go through, when they do (for the overview strip).
    pub fn collapse_rows_state(&self) -> Option<&CollapseState> {
        self.collapse_rows().then_some(&self.collapse)
    }

    /// Lines the collapse detection has read since it last started from scratch (`None`
    /// before a detection completes), for the tests of the incremental path.
    #[doc(hidden)]
    pub fn collapse_lines_fed(&self) -> Option<u64> {
        self.collapse.detector().map(Detector::lines_fed)
    }

    /// Whether a detection is under way: groups may still change or arrive.
    pub fn collapse_pending(&self) -> bool {
        self.collapse_dirty.is_some()
    }

    /// The visible lines changed from line `from` on: the groups over them are formed
    /// again once the filter result is final (`update_collapse`).
    fn mark_collapse_dirty(&mut self, from: usize) {
        if !self.collapse.mode.is_on() {
            return;
        }
        let collapse_job = self
            .job
            .as_ref()
            .is_some_and(|j| j.kind == ScanKind::Collapse);
        if collapse_job && from > 0 {
            // The running scan covers the lines it started with; the rest comes after.
            self.collapse_after_job = Some(self.collapse_after_job.map_or(from, |f| f.min(from)));
            return;
        }
        let from = if self.collapse.detector_mut().is_none() {
            0
        } else {
            from
        };
        self.collapse_dirty = Some(self.collapse_dirty.map_or(from, |f| f.min(from)));
        if from == 0 {
            if collapse_job {
                self.job = None;
            }
            self.collapse_after_job = None;
            self.collapse.clear_groups();
        } else {
            self.collapse.drop_tail();
        }
        self.filter_generation = self.filter_generation.wrapping_add(1);
    }

    /// Detects the groups the visible lines need, once the filter result is final: on
    /// this thread up to `job_threshold_bytes` of lines to read, else as a `Collapse`
    /// scan after the running one. An append resumes from the last entry.
    fn update_collapse(&mut self) {
        let Some(from) = self.collapse_dirty else {
            return;
        };
        if !self.collapse.mode.is_on() {
            self.collapse_dirty = None;
            return;
        }
        if self.index_pending || self.pending_filter || self.pending_refresh_from.is_some() {
            return;
        }
        match self.job.as_ref().map(|j| j.kind) {
            None => {}
            // The lowest priority: it resumes once the detection is done.
            Some(ScanKind::Levels) => self.job = None,
            Some(_) => return,
        }
        let resumed = if from == 0 {
            None
        } else {
            self.collapse.detector_mut().map(|d| d.resume(from))
        };
        let start = resumed.unwrap_or(0);
        let start_offset = if start == 0 {
            self.bom_len()
        } else {
            self.line_offsets
                .get(start)
                .copied()
                .unwrap_or(self.source.len())
        };
        // An append goes on from the detector's end state (the groups before it stay);
        // anything else starts over.
        let mut detector = match self.collapse.take_detector().filter(|_| start > 0) {
            Some(detector) => {
                self.collapse.drop_tail();
                detector
            }
            None => {
                self.collapse.clear_groups();
                Box::new(
                    Detector::new(self.collapse.mode, self.timestamp_hint)
                        .with_entry_rule(self.field_parser.as_deref()),
                )
            }
        };
        if self.source.len().saturating_sub(start_offset) > self.job_threshold_bytes {
            // Kept until the scan ends: a scan that is displaced before it hands the
            // detector back is run again from scratch.
            self.collapse_after_job = None;
            self.collapse_dirty = Some(start);
            let visible = if !self.is_filter_active() {
                VisibleSet::All
            } else if self.has_context() {
                VisibleSet::Ranges(Arc::from(self.context_ranges.ranges()))
            } else {
                VisibleSet::Lines(Arc::from(self.filtered_lines.as_slice()))
            };
            self.start_job(JobSpec::Collapse { detector, visible }, start);
            self.filter_generation = self.filter_generation.wrapping_add(1);
            return;
        }
        self.collapse_dirty = None;
        let filtered = self.is_filter_active();
        let visible = &self.filtered_lines;
        let mut at = visible.partition_point(|&l| l < start);
        let mut ranges = self
            .has_context()
            .then(|| crate::context_lines::RangeCursor::new(self.context_ranges.ranges(), start));
        self.scan_lines(start, self.total_lines(), |idx, text| {
            let pos = if !filtered {
                Some(idx)
            } else if let Some(cursor) = ranges.as_mut() {
                cursor.pos(idx)
            } else if visible.get(at) == Some(&idx) {
                at += 1;
                Some(at - 1)
            } else {
                None
            };
            detector.feed(idx, text, pos);
            true
        });
        self.apply_detection(detector, start == 0);
    }

    /// Takes the groups a detection completed and its end state: the tail groups are
    /// recomputed from it, and after a detection from scratch only the expanded groups
    /// that still exist stay expanded.
    fn apply_detection(&mut self, mut detector: Box<Detector>, from_scratch: bool) {
        let groups = std::mem::take(&mut detector.groups);
        let tail = detector.tail_groups();
        let view = VisibleView {
            filtered: self.is_filter_active(),
            matches: &self.filtered_lines,
            context: &self.context_ranges,
            total: self.total_lines(),
        };
        let line_of = |pos: usize| view.line_at(pos);
        self.collapse.push_final(groups, line_of);
        self.collapse.set_tail(tail, line_of);
        if from_scratch {
            self.collapse.prune_open(line_of);
        }
        self.collapse.set_detector(detector);
        self.filter_generation = self.filter_generation.wrapping_add(1);
    }

    /// After the rows changed under the view: the row the top line moved to, for the
    /// viewer to scroll back to it. Follow mode stays at the bottom instead.
    fn keep_top_line(&mut self, top: Option<usize>) {
        if self.follow_tail {
            return;
        }
        if let Some(line) = top {
            self.pending_top_row = Some(self.row_of_line_or_next(line));
        }
    }

    /// The group whose first row is `row`, as the view shows it.
    pub fn collapsed_row(&self, row: usize) -> Option<CollapsedRow> {
        if !self.collapse_rows() {
            return None;
        }
        let group = self.collapse.group_heading_row(row)?;
        let first_line = self.line_at(group.pos)?;
        let last_line = self.line_at(group.end() - 1)?;
        let hidden = if group.open {
            None
        } else {
            Some((
                self.line_at(group.pos + group.entry_len as usize)?,
                last_line,
            ))
        };
        Some(CollapsedRow {
            count: group.count,
            open: group.open,
            first_line,
            last_line,
            hidden,
        })
    }

    /// Expands or collapses the group whose first row is `row` (a click on its badge).
    pub fn toggle_collapsed_row(&mut self, row: usize) -> bool {
        let Some(group) = self
            .collapse_rows()
            .then(|| self.collapse.group_heading_row(row))
            .flatten()
        else {
            return false;
        };
        let Some(line) = self.line_at(group.pos) else {
            return false;
        };
        self.collapse.set_open(group.pos, line, !group.open);
        self.filter_generation = self.filter_generation.wrapping_add(1);
        true
    }

    /// Expands the group that hides `line`, so a jump to that exact line can show it.
    pub fn reveal_line(&mut self, line: usize) {
        if !self.collapse_rows() {
            return;
        }
        let Some(pos) = self.pos_of_line(line) else {
            return;
        };
        let Some(group) = self.collapse.group_of_pos(pos) else {
            return;
        };
        if group.open || pos < group.pos + group.entry_len as usize {
            return;
        }
        if let Some(head) = self.line_at(group.pos) {
            self.collapse.set_open(group.pos, head, true);
            self.filter_generation = self.filter_generation.wrapping_add(1);
        }
    }

    /// Lines a click on the row of `line` selects: the whole group when `line` is the
    /// first line of a closed group, the line alone otherwise.
    fn row_selection(&self, line: usize) -> Vec<usize> {
        let group = self
            .collapse_rows()
            .then(|| self.pos_of_line(line))
            .flatten()
            .and_then(|pos| self.collapse.group_of_pos(pos).filter(|g| g.pos == pos));
        match group {
            Some(g) if !g.open => (g.pos..g.end()).filter_map(|p| self.line_at(p)).collect(),
            _ => vec![line],
        }
    }

    /// Search and bookmark marks of row `row`, whose first line is `line`: whether it, or
    /// a line its closed group hides, is a search hit, the current hit, bookmarked.
    pub fn row_marks(&self, row: usize, line: usize, has_search: bool) -> (bool, bool, bool) {
        let current = self.current_search_line();
        let mut hit = has_search && self.search_hit_covers(line);
        let mut active = current == Some(line);
        let mut bookmarked = self.is_bookmarked(line);
        if let Some((first, last)) = self.collapsed_row(row).and_then(|c| c.hidden) {
            if has_search && !hit {
                let i = self.search_matches.partition_point(|&l| l < first);
                hit = self.search_matches.get(i).is_some_and(|&l| l <= last);
            }
            active |= current.is_some_and(|c| (first..=last).contains(&c));
        }
        bookmarked |= self.hidden_bookmark(row).is_some();
        (hit, active, bookmarked)
    }

    /// Whether `line` is a search hit, or a line a multi-line hit continues on.
    pub fn search_hit_covers(&self, line: usize) -> bool {
        let i = self.search_matches.partition_point(|&l| l <= line);
        if i == 0 {
            return false;
        }
        self.search_matches[i - 1] == line
            || self.search_ends.get(i - 1).is_some_and(|&end| end >= line)
    }

    /// Whether `line` is a row a multi-line hit continues on, not the first line of a hit.
    pub fn search_hit_continues(&self, line: usize) -> bool {
        self.search_matches.binary_search(&line).is_err() && self.search_hit_covers(line)
    }

    /// The visible lines hit `idx` covers after its first one (0 for a one-line hit).
    pub fn search_hit_extra_lines(&self, idx: usize) -> usize {
        let (Some(&first), Some(&end)) = (self.search_matches.get(idx), self.search_ends.get(idx))
        else {
            return 0;
        };
        if end <= first {
            return 0;
        }
        match (self.pos_of_line(first), self.pos_of_line(end)) {
            (Some(a), Some(b)) => b.saturating_sub(a),
            _ => end - first,
        }
    }

    /// A bookmarked line the closed group of row `row` hides, and whether it is a manual
    /// bookmark (preferred) rather than an automatic one: the group row carries its mark.
    /// Called for every drawn group row, so the answer is cached per row until the
    /// groups, the filter or the bookmarks change.
    pub fn hidden_bookmark(&self, row: usize) -> Option<(usize, bool)> {
        let key = (
            self.filter_generation,
            self.bookmarks_generation,
            self.bookmarks.len(),
            self.auto_bookmarks.len(),
            self.dismissed_auto.len(),
        );
        let mut cache = self.hidden_bookmark_cache.borrow_mut();
        if cache.0 != key {
            *cache = (key, HashMap::new());
        }
        *cache
            .1
            .entry(row)
            .or_insert_with(|| self.find_hidden_bookmark(row))
    }

    /// `hidden_bookmark` without the cache. The bookmarks in the group's file span can
    /// far outnumber its visible lines (a rule bookmarking the lines a filter hides): the
    /// span's bookmarks are walked only while they are fewer than the hidden visible
    /// lines, which are walked instead past that.
    fn find_hidden_bookmark(&self, row: usize) -> Option<(usize, bool)> {
        let group = self
            .collapse_rows()
            .then(|| self.collapse.group_heading_row(row))
            .flatten()
            .filter(|g| !g.open)?;
        let hidden = group.pos + group.entry_len as usize..group.end();
        let first = self.line_at(hidden.start)?;
        let last = self.line_at(hidden.end - 1)?;
        let budget = hidden.len();
        let first_visible = |set: &BTreeSet<usize>, live: &dyn Fn(usize) -> bool| {
            let mut in_span = set.range(first..=last).filter(|&&l| live(l));
            for _ in 0..budget {
                match in_span.next() {
                    Some(&line) if self.pos_of_line(line).is_some() => return Some(line),
                    Some(_) => {}
                    None => return None,
                }
            }
            hidden
                .clone()
                .filter_map(|p| self.line_at(p))
                .find(|l| set.contains(l) && live(*l))
        };
        if let Some(line) = first_visible(&self.bookmarks, &|_| true) {
            return Some((line, true));
        }
        first_visible(&self.auto_bookmarks, &|l| !self.dismissed_auto.contains(&l))
            .map(|line| (line, false))
    }

    /// The hit to go to after hit `next - 1` (on `from_line`): past the hits hidden in a
    /// closed group whose row is at or above the one of `from_line`, which F3 already
    /// landed on.
    fn skip_hidden_hits_forward(&self, mut next: usize, from_line: usize) -> usize {
        let Some(from_row) = self.get_visible_row_of_line(from_line) else {
            return next;
        };
        while let Some(&line) = self.search_matches.get(next) {
            let Some(pos) = self.pos_of_line(line) else {
                break;
            };
            let (row, hidden) = self.collapse.row_of_pos(pos);
            if !hidden || row > from_row {
                break;
            }
            let Some(last) = self
                .collapse
                .group_of_pos(pos)
                .and_then(|g| self.line_at(g.end() - 1))
            else {
                break;
            };
            next = self.search_matches.partition_point(|&l| l <= last);
        }
        next
    }

    /// The hit to go to before `from_line` (SHIFT + F3), from candidate `prev`: past the
    /// other hits of the row of `from_line`, and onto the first hit of a closed group's
    /// row, the one F3 lands on. `None` when that passes the first hit.
    fn skip_hidden_hits_backward(
        &self,
        mut prev: usize,
        from_line: Option<usize>,
    ) -> Option<usize> {
        let from_row = from_line.and_then(|l| self.get_visible_row_of_line(l));
        loop {
            let row = self.get_visible_row_of_line(self.search_matches[prev]);
            if row.is_none() || row != from_row {
                break;
            }
            let head = self.get_actual_line_idx(row?)?;
            prev = self
                .search_matches
                .partition_point(|&l| l < head)
                .checked_sub(1)?;
        }
        let line = self.search_matches[prev];
        let pos = self.pos_of_line(line)?;
        let (row, hidden) = self.collapse.row_of_pos(pos);
        if !hidden {
            return Some(prev);
        }
        let head = self.get_actual_line_idx(row)?;
        let first = self.search_matches.partition_point(|&l| l < head);
        if self.search_matches.get(first) == Some(&head) {
            return Some(first);
        }
        let group = self.collapse.group_of_pos(pos)?;
        let first_hidden = self.line_at(group.pos + group.entry_len as usize)?;
        Some(self.search_matches.partition_point(|&l| l < first_hidden))
    }

    /// Clipboard text of the selection as the view shows it: one line per row, a closed
    /// group's row followed by its `×N` badge.
    pub fn copy_selection_as_shown(&self) -> Option<String> {
        let lines = if self.has_selection() {
            self.selected_lines()
        } else {
            self.current_search_line().into_iter().collect()
        };
        if lines.is_empty() {
            return None;
        }
        // In the column view a row is copied as its cells, tab-separated.
        let columns = if self.columns_shown() {
            self.field_columns()
        } else {
            Vec::new()
        };
        let mut spans = crate::fields::FieldSpans::new();
        // A group's hidden lines come after the rows of its first entry: rows are
        // remembered, not compared with the previous one.
        let mut rows_seen = BTreeSet::new();
        let mut out = String::new();
        let mut written = 0usize;
        for line in lines {
            let row = self.get_visible_row_of_line(line);
            let first = match row {
                Some(row) if !rows_seen.insert(row) => continue,
                Some(row) => self.get_actual_line_idx(row).unwrap_or(line),
                None => line,
            };
            if written > 0 {
                out.push('\n');
            }
            written += 1;
            if let Some(text) = self.get_line(first) {
                match self.cells_as_shown(first, &text, &columns, &mut spans) {
                    Some(cells) => out.push_str(&cells),
                    None => out.push_str(&text),
                }
            }
            if let Some(group) = row
                .and_then(|r| self.collapsed_row(r))
                .filter(|c| !c.open && c.first_line == first)
            {
                out.push(' ');
                out.push_str(&badge_text(group.count));
            }
        }
        Some(out)
    }

    /// `text` as the column view shows it: the `columns` cells then the message, joined by
    /// tabs. `None` outside the column view, or for a line without the parser's shape
    /// (drawn across the columns as it is).
    fn cells_as_shown(
        &self,
        line_idx: usize,
        text: &str,
        columns: &[String],
        spans: &mut crate::fields::FieldSpans,
    ) -> Option<String> {
        let parser = self
            .field_parser
            .as_deref()
            .filter(|_| self.columns_shown())?;
        let row = crate::fields::row_fields(parser, text, spans);
        if !row.shaped {
            return None;
        }
        let row = if self.record_tails.is_empty() {
            row
        } else {
            crate::fields::row_fields(parser, &self.record_text(line_idx, text), spans)
        };
        let mut cells: Vec<&str> = columns.iter().map(|k| row.get(k).unwrap_or("")).collect();
        let message = row.message(columns);
        cells.push(&message);
        Some(cells.join("\t"))
    }

    pub fn is_line_visible(&self, idx: usize) -> bool {
        if self.has_context() {
            // Matches and context lines alike, whatever the filters say about the latter.
            return self.filtered_view().pos_of_line(idx).is_some();
        }
        if !self.in_time_range(idx) || self.is_hidden(idx) {
            return false;
        }
        let Some(line) = self.get_line(idx) else {
            return false;
        };
        if self.filter.excluded(&line) {
            return false;
        }
        let continuation = crate::fields::is_continuation(self.field_parser.as_deref(), &line);
        if self.filter.included(&line)
            && self.filter.level_passes(&line)
            && !(continuation && self.filter.patterns.is_some())
            && self
                .filter
                .patterns
                .as_ref()
                .is_none_or(|p| p.passes(&line))
        {
            return true;
        }
        // A stack trace continuation line is shown with its (nearest non-continuation) parent.
        if continuation {
            return self.parent_visible_before(idx);
        }
        false
    }

    /// Whether the time window lets this line through. A line with no timestamp at all -
    /// the banner lines before the first timed entry - cannot be placed in time, so it is
    /// hidden while a window is set; without a window nothing is filtered.
    pub fn in_time_range(&self, idx: usize) -> bool {
        if self.time_from.is_none() && self.time_to.is_none() {
            return true;
        }
        time_window_contains(self.line_timestamp(idx), self.time_from, self.time_to)
    }

    /// The time window, when one is set: `(from, to)`, either side optional.
    pub fn time_window(&self) -> Option<(Option<i64>, Option<i64>)> {
        self.is_time_filtered()
            .then_some((self.time_from, self.time_to))
    }

    /// The include / exclude / level filter as a job evaluates it, `None` when it is off.
    pub fn filter_spec(&self) -> Option<FilterSpec> {
        self.filter.is_active().then(|| self.filter.clone())
    }

    /// The file a job reads and the range covering every line indexed so far, from the
    /// start of the file, as the stream's own full scans see it (encoding, BOM, ANSI mode).
    pub fn full_scan_range(&self) -> (PathBuf, ScanRange) {
        let file = self
            .current_file
            .clone()
            .unwrap_or_else(|| self.path.clone());
        let range = ScanRange {
            start_offset: self.bom_len(),
            end_offset: self.source.len(),
            start_line: 0,
            encoding: self.encoding,
            ansi: self.ansi_effective(),
            parent_visible: false,
            level_window: self.level_window(),
            parser: self.field_parser.clone(),
        };
        (file, range)
    }

    /// Sets the time window and refreshes what is visible. `None` on a side leaves it open.
    /// The window needs the whole file timed: over a half-timed cache it would hide the
    /// lines that simply have not been read yet. On a stream still being timed in the
    /// background the window is held (`time_range_pending`) and applied when timing
    /// finishes; until then the view keeps what it showed.
    pub fn set_time_range(&mut self, from: Option<i64>, to: Option<i64>) {
        self.pending_window = None;
        if from.is_none() && to.is_none() {
            self.apply_time_window(None, None);
            return;
        }
        self.pending_window = Some(PendingWindow::Range(from, to));
        self.request_timestamps();
    }

    /// Makes `[from, to]` the visible window over a complete cache. Returns whether the
    /// view was refreshed (it is not when the window did not change).
    fn apply_time_window(&mut self, from: Option<i64>, to: Option<i64>) -> bool {
        if self.time_from == from && self.time_to == to {
            return false;
        }
        self.time_from = from;
        self.time_to = to;
        self.refresh_filters();
        true
    }

    /// Whether the time window has a relative side (`-15m`, `now`): it slides with the
    /// clock, re-read every `LIVE_WINDOW_PERIOD` (see `slide_live_window_at`).
    pub fn time_window_live(&self) -> bool {
        self.is_time_filtered()
            && (is_relative_time(&self.time_from_text) || is_relative_time(&self.time_to_text))
    }

    /// Whether a live window moves in place (`slide_time_window`): the log's timestamps
    /// never go back. Otherwise it is refiltered at most once every `LIVE_FULL_REFRESH`.
    pub fn time_window_slides_in_place(&self) -> bool {
        !self.timestamps_unordered()
    }

    /// Re-reads a live window at `now` (display clock) and moves its bounds. On a log
    /// whose timestamps never go back, the lines that left the window are dropped from the
    /// front and only the lines between the old and the new "to" are read, so the cost
    /// follows the lines that changed, not the file. Otherwise (a log that goes back in
    /// time, context lines, a filter or search scan running, a bound moving back) the
    /// filters run again, at most once every `LIVE_FULL_REFRESH`, keeping the top line.
    /// Nothing moves while "Show in context" suspends the filters.
    pub fn slide_live_window_at(&mut self, now: i64) {
        if !self.time_window_live() || self.pending_window.is_some() || self.context.is_some() {
            return;
        }
        let (from_text, to_text) = (self.time_from_text.clone(), self.time_to_text.clone());
        let (from, from_ok, to, to_ok) = self.parse_time_texts_at(&from_text, &to_text, now);
        if !(from_ok && to_ok) || (from, to) == (self.time_from, self.time_to) {
            return;
        }
        if self.slide_time_window(from, to) {
            return;
        }
        if self
            .live_refiltered_at
            .is_some_and(|at| at.elapsed() < LIVE_FULL_REFRESH)
        {
            return;
        }
        self.live_refiltered_at = Some(Instant::now());
        let top = self.view_top_line;
        if self.apply_time_window(from, to) {
            self.keep_top_line(top);
        }
    }

    /// Moves the window forward on an ordered, fully timed log without running the
    /// filters over the whole file. Returns `false` when that cannot be done here.
    fn slide_time_window(&mut self, from: Option<i64>, to: Option<i64>) -> bool {
        let forward = |old: Option<i64>, new: Option<i64>| match (old, new) {
            (None, None) => true,
            (Some(old), Some(new)) => new >= old,
            _ => false,
        };
        // Scans that build the visible lines or the hits conflict; level, collapse and
        // automatic-bookmark scans do not (their results follow the rows).
        let conflicting_job = self.job.as_ref().is_some_and(|j| {
            matches!(
                j.kind,
                ScanKind::Filter | ScanKind::Search | ScanKind::Timestamps | ScanKind::Index
            )
        });
        if self.timestamps_unordered()
            || !self.timestamps_complete()
            || conflicting_job
            || self.index_pending
            || self.has_context()
            || !forward(self.time_from, from)
            || !forward(self.time_to, to)
        {
            return false;
        }
        let old_to = self.time_to;
        self.time_from = from;
        self.time_to = to;
        // Untimed lines (`NO_TIMESTAMP`, the smallest value) stay before the cut.
        let cut = from.map_or(0, |f| self.timestamps.partition_point(|&ts| ts < f));
        let dropped = self.filtered_lines.partition_point(|&idx| idx < cut);
        // The lines the moved "to" lets in: after the old bound, up to the new one. On an
        // ordered log every visible line lies before them, and those after stay hidden.
        let admitted = match (old_to, to) {
            (Some(old), Some(new)) if new > old => {
                let first = self.timestamps.partition_point(|&ts| ts <= old);
                let last = self.timestamps.partition_point(|&ts| ts <= new);
                (first < last).then_some((first.max(cut), last))
            }
            _ => None,
        };
        if dropped == 0 && admitted.is_none() {
            return true;
        }
        let top = self.view_top_line;
        if dropped > 0 {
            let kept = self.filtered_lines.split_off(dropped);
            self.clear_filtered();
            self.extend_filtered(kept);
        }
        let admitted_from = admitted.map(|(first, _)| first);
        if let Some((first, last)) = admitted {
            let fresh = self.visible_between(first, last);
            self.extend_filtered(fresh);
        }
        // The hits follow: trimmed at the front, searched again over the admitted lines
        // (or from the start when the list is capped and the counts cannot be cut).
        if !self.last_searched_query.is_empty() {
            if self.search_capped() {
                self.refresh_search_from(0);
            } else {
                let gone = self.search_matches.partition_point(|&idx| idx < cut);
                if gone > 0 {
                    self.search_matches.drain(..gone);
                    self.search_total = self.search_matches.len();
                    let left = self.search_matches.len();
                    self.current_match_idx = self
                        .current_match_idx
                        .map(|i| i.saturating_sub(gone))
                        .filter(|_| left > 0);
                    self.search_generation = self.search_generation.wrapping_add(1);
                }
                if let Some(first) = admitted_from {
                    self.refresh_search_from(first);
                }
            }
        }
        self.filter_generation = self.filter_generation.wrapping_add(1);
        // The groups are formed over the visible positions, which all moved.
        self.mark_collapse_dirty(0);
        self.update_collapse();
        self.keep_top_line(top);
        true
    }

    /// The visible lines among `[start, end)` under the text, level and time filters, a
    /// stack-trace line following its entry: what a filter pass over that range keeps.
    fn visible_between(&self, start: usize, end: usize) -> Vec<usize> {
        let mut fresh = Vec::new();
        let mut parent_visible = self.parent_visible_before(start);
        self.scan_lines(start, end, |idx, line| {
            let (visible, next) = self.filter.visible_in_sequence(line, parent_visible);
            parent_visible = next;
            if visible && self.in_time_range(idx) && !self.is_hidden(idx) {
                fresh.push(idx);
            }
            true
        });
        fresh
    }

    /// Whether a window has been entered and waits for the stream to be timed.
    pub fn time_range_pending(&self) -> bool {
        self.pending_window.is_some()
    }

    /// The instant bare times like `14:02` are anchored to: the first timestamp in the
    /// stream, so a log from last week reads the way it is written. Falls back to now for
    /// a stream that has no timestamps at all.
    pub fn time_reference(&self) -> i64 {
        self.first_timestamp().unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0)
        })
    }

    /// First timestamp of the timed lines, `None` while none carries one. Timestamps are
    /// inherited forward, so the lines without one form a prefix of the cache and the
    /// first timestamp is found by a binary search, cheap enough for every frame.
    pub fn first_timestamp(&self) -> Option<i64> {
        let at = self.timestamps.partition_point(|&ts| ts == NO_TIMESTAMP);
        self.timestamps.get(at).copied()
    }

    /// Timestamp of the last timed line (its own or the one it inherits), `None` while
    /// none carries one: once a line has a timestamp, every line after it has one.
    pub fn last_timestamp(&self) -> Option<i64> {
        self.timestamps
            .last()
            .copied()
            .filter(|&ts| ts != NO_TIMESTAMP)
    }

    /// Records the lines from `from` on that go back in time past the tolerance, comparing
    /// each timestamp with the line above's (a line without one carries the entry's, so it
    /// never jumps).
    fn note_out_of_order(&mut self, from: usize) {
        let tolerance = self.out_of_order_tolerance_ms;
        if tolerance <= 0 {
            return;
        }
        for i in from.max(1)..self.timestamps.len() {
            let (prev, cur) = (self.timestamps[i - 1], self.timestamps[i]);
            if prev == NO_TIMESTAMP || cur == NO_TIMESTAMP || prev - cur <= tolerance {
                continue;
            }
            if self.out_of_order.len() < MAX_OUT_OF_ORDER {
                self.out_of_order.push((i, cur - prev));
            } else {
                self.out_of_order_more += 1;
            }
        }
    }

    /// Sets the tolerance of the out-of-order marks and finds them again (0: none).
    pub fn set_out_of_order_tolerance(&mut self, ms: i64) {
        let ms = ms.max(0);
        if ms == self.out_of_order_tolerance_ms {
            return;
        }
        self.out_of_order_tolerance_ms = ms;
        self.out_of_order.clear();
        self.out_of_order_more = 0;
        self.note_out_of_order(1);
    }

    /// The out-of-order lines found so far with their jump back (negative milliseconds).
    pub fn out_of_order_lines(&self) -> &[(usize, i64)] {
        &self.out_of_order
    }

    /// How many lines go back in time, the ones past the list's cap included.
    pub fn out_of_order_count(&self) -> usize {
        self.out_of_order.len() + self.out_of_order_more
    }

    /// The jump back of line `idx` when it is out of order.
    pub fn out_of_order_jump(&self, idx: usize) -> Option<i64> {
        self.out_of_order
            .binary_search_by_key(&idx, |&(line, _)| line)
            .ok()
            .map(|i| self.out_of_order[i].1)
    }

    /// Whether the timestamps go backwards through most of the log (a file written in
    /// reverse order): the marks would cover it, so one notice says it instead.
    pub fn timestamps_go_backwards(&self) -> bool {
        let count = self.out_of_order_count();
        count >= 10 && count * 2 > self.timestamps_parsed
    }

    /// The next (or, `forward` false, previous) visible out-of-order line after `from`,
    /// wrapping around.
    pub fn next_out_of_order(&self, from: Option<usize>, forward: bool) -> Option<usize> {
        let visible = |&&(line, _): &&(usize, i64)| self.get_visible_row_of_line(line).is_some();
        let list = &self.out_of_order;
        if forward {
            let start = from.map_or(0, |f| list.partition_point(|&(l, _)| l <= f));
            list[start..]
                .iter()
                .find(visible)
                .or_else(|| list[..start].iter().find(visible))
        } else {
            let end = from.map_or(list.len(), |f| list.partition_point(|&(l, _)| l < f));
            list[..end]
                .iter()
                .rev()
                .find(visible)
                .or_else(|| list[end..].iter().rev().find(visible))
        }
        .map(|&(line, _)| line)
    }

    /// Goes to the next (or previous) visible out-of-order line and selects it.
    pub fn walk_out_of_order(&mut self, forward: bool) -> Option<usize> {
        let target = self.next_out_of_order(self.out_of_order_cursor, forward)?;
        self.out_of_order_cursor = Some(target);
        self.select_row(target);
        self.scroll_to_line = Some(target);
        self.reveal_line(target);
        Some(target)
    }

    /// Whether a timestamp of the timed lines goes back in time, which makes the first
    /// and last timestamps something other than the earliest and the latest.
    pub fn timestamps_unordered(&self) -> bool {
        self.timestamps_unordered
    }

    /// Reads the two time fields: each side's instant (`None` = open or unreadable) and
    /// whether it parsed. The "to" side covers the whole minute or second it names.
    fn parse_time_fields(&self) -> (Option<i64>, bool, Option<i64>, bool) {
        self.parse_time_texts(&self.time_from_text, &self.time_to_text)
    }

    /// Reads a typed from / to pair as the time range popup does: `(from, from_ok, to,
    /// to_ok)`, `to` at the end of the unit typed, both in cache milliseconds.
    fn parse_time_texts(
        &self,
        from_text: &str,
        to_text: &str,
    ) -> (Option<i64>, bool, Option<i64>, bool) {
        self.parse_time_texts_at(from_text, to_text, self.now_on_display_clock())
    }

    /// `parse_time_texts` with "now" given (on the display clock): a relative side
    /// (`-15m`, `-1h30m`, `now`) is counted back from it.
    fn parse_time_texts_at(
        &self,
        from_text: &str,
        to_text: &str,
        now: i64,
    ) -> (Option<i64>, bool, Option<i64>, bool) {
        // The fields are read on the display clock (the time display of the stream).
        let reference = self.to_display_clock(self.time_reference());
        let parse = |text: &str| -> (Option<i64>, bool) {
            if text.trim().is_empty() {
                return (None, true);
            }
            if let Some(millis) = crate::timestamp::parse_relative(text, now) {
                return (Some(millis), true);
            }
            match crate::timestamp::parse_user_time(text, reference) {
                Some(millis) => (Some(millis), true),
                None => (None, false),
            }
        };
        let (from, from_ok) = parse(from_text);
        let (to, to_ok) = parse(to_text);
        // A relative "to" is the exact instant; a typed one runs to the end of its unit.
        let to = to.map(|millis| {
            if is_relative_time(to_text) {
                millis
            } else {
                crate::timestamp::end_of_typed_time(to_text, millis)
            }
        });
        let from = from.map(|millis| self.from_display_clock(millis));
        let to = to.map(|millis| self.from_display_clock(millis));
        (from, from_ok, to, to_ok)
    }

    // ----- Time display -----

    /// How the rows show their leading timestamp.
    pub fn time_display(&self) -> crate::timestamp::TimeDisplay {
        self.time_display
    }

    /// What a timestamp without a zone suffix means.
    pub fn time_source_zone(&self) -> crate::timestamp::SourceZone {
        self.time_source_zone
    }

    /// The zone timestamps are read in: the stream's own, or while it is local the one its
    /// log format names.
    pub fn effective_source_zone(&self) -> crate::timestamp::SourceZone {
        match (self.time_source_zone, self.format_zone) {
            (crate::timestamp::SourceZone::Local, Some(zone)) => zone,
            (own, _) => own,
        }
    }

    /// Sets the time display; the timestamp cache is untouched (it keeps the printed
    /// clock), a time window set from typed text is read again on the new clock.
    pub fn set_time_display(&mut self, display: crate::timestamp::TimeDisplay) {
        if display != self.time_display {
            self.time_display = display;
            self.char_selection = None;
            self.view_columns_dirty = true;
            self.refresh_time_zone_sample();
            self.reread_time_window();
        }
    }

    /// Sets what a timestamp without a zone means; a typed time window is read again.
    pub fn set_time_source_zone(&mut self, zone: crate::timestamp::SourceZone) {
        if zone != self.time_source_zone {
            self.time_source_zone = zone;
            self.view_columns_dirty = true;
            self.reread_time_window();
        }
    }

    /// A window set from typed text, read again on the current display clock.
    fn reread_time_window(&mut self) {
        if self.time_from_text.trim().is_empty() && self.time_to_text.trim().is_empty() {
            return;
        }
        let (from, to) = (self.time_from_text.clone(), self.time_to_text.clone());
        let (from_ok, to_ok) = self.apply_time_range_text(&from, &to);
        self.time_range_error = !from_ok || !to_ok;
    }

    /// Reads again which zone the stream's timestamps state, from its first timed lines,
    /// after a reload (cheap otherwise: called by the viewer every frame).
    pub fn refresh_time_zone_sample(&mut self) {
        if self.time_display == crate::timestamp::TimeDisplay::Written
            || self
                .time_zone_sample
                .is_some_and(|(generation, _, _)| generation == self.reload_generation)
        {
            return;
        }
        let total = self.total_lines();
        let zone = (0..total.min(TIMESTAMP_RATE_SAMPLE))
            .filter_map(|idx| self.get_line(idx))
            .find_map(|line| {
                crate::timestamp::detect_timestamp_zoned(
                    &line,
                    crate::timestamp::FormatHint::Unknown,
                )
            })
            .map(|stamp| (stamp.zone_minutes, stamp.format));
        // Nothing timed among the few lines there are yet: sample again once more arrive.
        if zone.is_some() || total >= TIMESTAMP_RATE_SAMPLE {
            let (zone, format) = zone.unwrap_or((None, crate::timestamp::FormatHint::Unknown));
            self.time_zone_sample = Some((self.reload_generation, zone, format));
        }
    }

    /// Zone of the stream's timestamps, as sampled.
    fn sampled_zone(&self) -> Option<i32> {
        self.time_zone_sample.and_then(|(_, zone, _)| zone)
    }

    /// A timestamp of the cache (the printed clock) on the display clock: the value the
    /// time span, the time range popup, the histogram and the tooltips show.
    pub fn to_display_clock(&self, printed: i64) -> i64 {
        use crate::timestamp::{stamp_to_utc, utc_to_display, TimeDisplay};
        if self.time_display == TimeDisplay::Written || printed == NO_TIMESTAMP {
            return printed;
        }
        let local = crate::timestamp::local_offset_millis;
        let utc = stamp_to_utc(
            printed,
            self.sampled_zone(),
            self.effective_source_zone(),
            &local,
        );
        utc_to_display(utc, self.time_display, &local)
    }

    /// The current instant on the display clock: the local clock "as written" (what the
    /// calendar calls today), else now in the display zone.
    pub fn now_on_display_clock(&self) -> i64 {
        use crate::timestamp::{local_now_millis, utc_to_display, TimeDisplay};
        if self.time_display == TimeDisplay::Written {
            return local_now_millis();
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        utc_to_display(
            now,
            self.time_display,
            &crate::timestamp::local_offset_millis,
        )
    }

    /// A time read on the display clock (typed by the user) on the printed clock of the
    /// cache.
    pub fn from_display_clock(&self, shown: i64) -> i64 {
        use crate::timestamp::{display_to_utc, utc_to_stamp, TimeDisplay};
        if self.time_display == TimeDisplay::Written {
            return shown;
        }
        let local = crate::timestamp::local_offset_millis;
        let utc = display_to_utc(shown, self.time_display, &local);
        utc_to_stamp(
            utc,
            self.sampled_zone(),
            self.effective_source_zone(),
            &local,
        )
    }

    /// The leading timestamp of a drawn row's `text` as the time display shows it: the
    /// byte range to replace and its text, `None` "as written" or without a timestamp.
    pub fn display_time(&self, text: &str) -> Option<(usize, usize, String)> {
        use crate::timestamp::FormatHint;
        // The stream's own format first; bare epoch values only on an epoch stream.
        let sampled = self.time_zone_sample.map(|(_, _, format)| format);
        let hint = match self.timestamp_hint {
            FormatHint::Unknown => sampled.unwrap_or(FormatHint::Unknown),
            known => known,
        };
        crate::timestamp::display_timestamp_with(
            text,
            hint,
            hint == FormatHint::Epoch,
            self.effective_source_zone(),
            self.time_display,
            &crate::timestamp::local_offset_millis,
        )
    }

    /// Applies the two fields as the user typed them. Returns which side failed to parse,
    /// so the field can say so; an empty side is an open end, not an error. On a stream
    /// still being timed in the background the window is held and the fields are read
    /// again when it applies: the day a bare `14:02` belongs to comes from the first
    /// timestamp of the log.
    pub fn apply_time_range_text(&mut self, from_text: &str, to_text: &str) -> (bool, bool) {
        self.time_from_text = from_text.to_owned();
        self.time_to_text = to_text.to_owned();
        if from_text.trim().is_empty() && to_text.trim().is_empty() {
            self.pending_window = None;
            self.apply_time_window(None, None);
            return (true, true);
        }
        self.pending_window = Some(PendingWindow::Texts);
        // The window is filtered in full now: a live one starts its minute from here.
        self.live_refiltered_at = Some(Instant::now());
        self.live_checked_at = Instant::now();
        self.request_timestamps();
        let (_, from_ok, _, to_ok) = self.parse_time_fields();
        (from_ok, to_ok)
    }

    /// Clears the window, a held one included, and the two fields. A background timing
    /// scan keeps running: the cache is useful to the next window or time jump.
    pub fn clear_time_range(&mut self) {
        self.time_from_text.clear();
        self.time_to_text.clear();
        self.pending_window = None;
        self.apply_time_window(None, None);
    }

    /// Times every indexed line, in bounded passes, on the calling thread. The interface
    /// goes through `request_timestamps`, which moves a large file to a background scan;
    /// this stays for the tests and the benchmark.
    pub fn ensure_timestamps(&mut self) {
        while !self.fill_timestamps() {}
    }

    /// Whether anything waits on the timestamp cache being complete.
    fn wants_timestamps(&self) -> bool {
        self.timestamps_wanted
            || self.pending_window.is_some()
            || self.pending_goto_time.is_some()
            || self.is_time_filtered()
            || matches!(self.search_scope, SearchScope::Time { .. })
    }

    /// Asks for every line to be timed. When the untimed lines take at most
    /// `job_threshold_bytes` this happens right here, as appends always did; above that on
    /// a background `Timestamps` scan, started now or as soon as the running scan allows
    /// it: after the index, in place of a level scan (which resumes afterwards), after a
    /// filter or search scan. Whatever waits on the cache is applied once it is complete.
    fn request_timestamps(&mut self) {
        if self.timestamps_complete() {
            self.on_timestamps_complete();
            return;
        }
        self.timestamps_wanted = true;
        if self.index_pending {
            return;
        }
        let running = self.job.as_ref().map(|j| j.kind);
        if running == Some(ScanKind::Timestamps) {
            return;
        }
        let from = self.timestamps.len();
        let remaining = self.source.len().saturating_sub(self.line_offsets[from]);
        if remaining <= self.job_threshold_bytes {
            self.ensure_timestamps();
            self.on_timestamps_complete();
            return;
        }
        match running {
            None | Some(ScanKind::Levels) => {
                // The scan continues the prefix: what the first untimed line inherits and
                // the format that matched last, exactly what `fill_timestamps` reads.
                let inherited = if from == 0 {
                    NO_TIMESTAMP
                } else {
                    self.timestamps[from - 1]
                };
                let hint = self.timestamp_hint;
                // Levels come along from where their cache stops, when that is inside
                // the range; a cache behind it is completed by a level scan afterwards.
                let levels_from = (self.levels.len() >= from).then_some(self.levels.len());
                self.timing_levels_next = levels_from;
                let spec = JobSpec::Timestamps {
                    inherited,
                    hint,
                    levels_from,
                };
                self.start_job(spec, from);
            }
            // Queued behind the filter or search scan, started from `finish_job`.
            _ => {}
        }
    }

    /// The cache covers every line: apply the window and the time jump that waited for
    /// it. Returns whether a held window was applied, in which case the filters and the
    /// search have just been refreshed from scratch.
    fn on_timestamps_complete(&mut self) -> bool {
        self.timestamps_wanted = false;
        let refreshed = match self.pending_window.take() {
            None => false,
            Some(PendingWindow::Range(from, to)) => self.apply_time_window(from, to),
            Some(PendingWindow::Texts) => {
                let (from, _, to, _) = self.parse_time_fields();
                self.apply_time_window(from, to)
            }
        };
        if let Some(input) = self.pending_goto_time.take() {
            let result = self.resolve_goto_time(&input);
            if let Some(target) = result {
                // The jump the user asked for a while ago: like any jump, it stops follow.
                self.scroll_to_line = Some(target.line);
                self.follow_tail = false;
                self.reveal_line(target.line);
            }
            self.goto_time_result = Some(result);
        }
        refreshed
    }

    /// Whether a go-to-time request waits for the stream to be timed.
    pub fn goto_time_waiting(&self) -> bool {
        self.pending_goto_time.is_some()
    }

    /// Outcome of a go-to-time request that waited for the timing, once, for the Ctrl+G
    /// popup: `Some(None)` when the time could not be resolved.
    pub fn take_goto_time_result(&mut self) -> Option<Option<GotoTarget>> {
        self.goto_time_result.take()
    }

    /// Drops a go-to-time request that is still waiting (the popup was closed). The
    /// timing itself goes on.
    pub fn cancel_goto_time(&mut self) {
        self.pending_goto_time = None;
        self.goto_time_result = None;
    }

    /// First line at or after `millis`. Bisects when the log runs forward in time, which
    /// is the normal case; scans when it does not, because a bisection would land anywhere.
    pub fn goto_time(&self, millis: i64) -> Option<usize> {
        let timed = self.timestamps.len();
        if timed == 0 {
            return None;
        }
        if self.timestamps_unordered {
            return self.timestamps[..timed]
                .iter()
                .position(|&ts| ts != NO_TIMESTAMP && ts >= millis);
        }
        let at = self.timestamps[..timed].partition_point(|&ts| ts == NO_TIMESTAMP || ts < millis);
        (at < timed).then_some(at)
    }

    /// Earliest and latest timestamp among the visible lines, for the stream status bar.
    /// On a forward-running log these are the first and the last visible timed lines,
    /// found from each end without walking the whole view and without needing the cache:
    /// a stream nobody has filtered by time still shows its span. An out-of-order log (known
    /// only once the cache is built) is scanned instead, bounded so a filter over millions
    /// of rows stays cheap.
    pub fn visible_time_span(&self) -> Option<(i64, i64)> {
        let count = self.visible_lines();
        let view = self.rows_view();
        let nth = |i: usize| -> usize { view.line_at(i).unwrap_or(i) };
        if self.timestamps_unordered {
            let mut span: Option<(i64, i64)> = None;
            for idx in (0..count).take(MAX_SPAN_SCAN).map(nth) {
                if let Some(millis) = self.line_timestamp(idx) {
                    span = Some(match span {
                        Some((lo, hi)) => (lo.min(millis), hi.max(millis)),
                        None => (millis, millis),
                    });
                }
            }
            return span;
        }
        let first = (0..count)
            .take(SPAN_PROBE_LINES)
            .find_map(|i| self.probe_timestamp(nth(i)))?;
        let last = (0..count)
            .rev()
            .take(SPAN_PROBE_LINES)
            .find_map(|i| self.probe_timestamp(nth(i)))?;
        Some((first.min(last), first.max(last)))
    }

    /// Timestamp of a line from the cache when it has been timed, else read from its own
    /// text. A continuation line is `None` on the second path: the caller moves on to the
    /// next line, which is what the span wants anyway.
    fn probe_timestamp(&self, idx: usize) -> Option<i64> {
        if idx < self.timestamps.len() {
            return self.line_timestamp(idx);
        }
        let line = self.get_line(idx)?;
        crate::fields::line_timestamp(self.field_parser.as_deref(), &line, self.timestamp_hint)
            .map(|(millis, _)| millis)
    }

    // ----- Time delta column, time anchor and selection elapsed time -----

    /// Asks for the stream to be timed for the time delta column. Never blocks on a large
    /// file: past the job threshold the timing runs as a background scan, and the rows
    /// not timed yet read `TimeDelta::Pending` meanwhile. Cheap to call every frame.
    pub fn want_timestamps(&mut self) {
        if !self.timestamps_complete() {
            self.request_timestamps();
        }
    }

    /// Line the time delta column measures from, if any.
    pub fn time_anchor(&self) -> Option<usize> {
        self.time_anchor
    }

    /// Makes `line` the time anchor; on the anchor line itself this clears it instead.
    pub fn toggle_time_anchor(&mut self, line: usize) {
        self.time_anchor = if self.time_anchor == Some(line) {
            None
        } else {
            Some(line)
        };
    }

    pub fn clear_time_anchor(&mut self) {
        self.time_anchor = None;
    }

    /// The time delta column of visible row `row`. Only a line with a timestamp of its own
    /// shows a value (a stack trace inherits its entry's time and would read `+0.000`),
    /// told apart by reading the line's head, which is cheap for the rows on screen. The
    /// value is the difference with the previous visible row, so it follows the filters;
    /// or, while an anchor is set, with the anchor line.
    pub fn row_time_delta(&self, row: usize) -> TimeDelta {
        let Some(line) = self.get_actual_line_idx(row) else {
            return TimeDelta::Blank;
        };
        if self.time_anchor == Some(line) {
            return TimeDelta::Anchor;
        }
        if line >= self.timestamps.len() {
            return TimeDelta::Pending;
        }
        let own = self.get_line(line).is_some_and(|text| {
            crate::fields::line_timestamp(self.field_parser.as_deref(), &text, self.timestamp_hint)
                .is_some()
        });
        let Some(millis) = self.line_timestamp(line).filter(|_| own) else {
            return TimeDelta::Blank;
        };
        let reference = match self.time_anchor {
            Some(anchor) if anchor >= self.timestamps.len() => return TimeDelta::Pending,
            Some(anchor) => anchor,
            None if row == 0 => return TimeDelta::Blank,
            // The last line of the previous row precedes this line, so it is timed too:
            // after a collapsed group, the last line the group hides.
            None => match self.row_span(row - 1) {
                Some((_, prev)) => prev,
                None => return TimeDelta::Blank,
            },
        };
        match self.line_timestamp(reference) {
            Some(from) => TimeDelta::Millis(millis.saturating_sub(from)),
            None => TimeDelta::Blank,
        }
    }

    /// Time from the first to the last selected row, in file order, and the number of
    /// selected rows, for the stream status bar. Ctrl+A spans the first and the last
    /// visible rows. `None` below two rows, on a stream without usable timestamps, or
    /// when either end has no known time; a negative span (out-of-order log) is kept.
    pub fn selection_elapsed(&self) -> Option<(i64, usize)> {
        if !self.timestamps_usable() {
            return None;
        }
        let (first, last, rows) = if self.selection_all {
            // Every visible line, those a collapsed group hides included.
            let rows = self.visible_lines();
            let last = self.line_at(rows.checked_sub(1)?)?;
            (self.line_at(0)?, last, rows)
        } else {
            let first = *self.selection.first()?;
            let last = *self.selection.last()?;
            (first, last, self.selection.len())
        };
        if rows < 2 {
            return None;
        }
        let span = self
            .line_timestamp(last)?
            .saturating_sub(self.line_timestamp(first)?);
        Some((span, rows))
    }

    /// Visibility of the nearest non-continuation line before `idx`, the state a sequential
    /// scan starting at `idx` needs for continuation lines.
    fn parent_visible_before(&self, idx: usize) -> bool {
        let mut curr = idx;
        while curr > 0 {
            curr -= 1;
            if let Some(line) = self.get_line(curr) {
                if !crate::fields::is_continuation(self.field_parser.as_deref(), &line) {
                    return self.filter.matches(&line);
                }
            }
        }
        false
    }

    pub fn is_line_visible_filtered(&self, idx: usize) -> bool {
        self.is_line_visible(idx)
    }

    pub fn find_matches(&self, query: &str) -> Vec<usize> {
        self.find_matches_from(query, 0, MAX_SEARCH_MATCHES).lines
    }

    /// Case-insensitive search over the visible lines `>= start`: the first `limit` hits
    /// are listed, the others only counted.
    fn find_matches_from(&self, query: &str, start: usize, limit: usize) -> LineHits {
        let mut hits = LineHits::default();
        if query.is_empty() {
            return hits;
        }
        let matcher = self.matcher_for(query);
        if let SearchMatcher::Multiline(re) = &matcher {
            return self.find_multiline_from(re, start, limit);
        }

        // Hits outside the search scope are not hits; a line scope bounds the walk too.
        let (lo, total) = self.scope_line_bounds();
        let start = start.max(lo);
        if start >= total {
            return hits;
        }
        let scoped = !self.search_scope.is_all();
        let check_match = |line: &str| -> bool { matcher.is_match(line) };
        let mut record = |idx: usize| {
            if idx >= total || (scoped && !self.in_search_scope(idx)) {
                return;
            }
            if hits.lines.len() < limit {
                hits.lines.push(idx);
            }
            hits.total += 1;
            hits.last = Some(idx);
        };

        if self.has_context() {
            // The rows shown, context rows included.
            let view = self.filtered_view();
            let first = view.pos_of_line_or_next(start);
            let shown = view.len().saturating_sub(first);
            if shown * 4 < total.saturating_sub(start) {
                // Sparse: reading only the shown lines beats scanning the file.
                for idx in (first..view.len())
                    .filter_map(|p| view.line_at(p))
                    .take_while(|&idx| idx < total)
                {
                    if let Some(line) = self.get_line(idx) {
                        if check_match(&line) {
                            record(idx);
                        }
                    }
                }
            } else {
                // Dense: one sequential pass, skipping the lines outside the ranges.
                let mut cursor =
                    crate::context_lines::RangeCursor::new(self.context_ranges.ranges(), start);
                self.scan_lines(start, total, |idx, line| {
                    if cursor.pos(idx).is_some() && check_match(line) {
                        record(idx);
                    }
                    !cursor.done()
                });
            }
        } else if self.is_filter_active() {
            let first = self.filtered_lines.partition_point(|&idx| idx < start);
            let visible = &self.filtered_lines[first..];
            if visible.len() * 4 < total.saturating_sub(start) {
                // Sparse filter: reading only the visible lines beats scanning the file.
                for &idx in visible.iter().take_while(|&&idx| idx < total) {
                    if let Some(line) = self.get_line(idx) {
                        if check_match(&line) {
                            record(idx);
                        }
                    }
                }
            } else {
                // Dense filter: one sequential pass, skipping the hidden lines.
                let mut p = 0;
                self.scan_lines(start, total, |idx, line| {
                    while p < visible.len() && visible[p] < idx {
                        p += 1;
                    }
                    if p < visible.len() && visible[p] == idx && check_match(line) {
                        record(idx);
                    }
                    true
                });
            }
        } else {
            self.scan_lines(start, total, |idx, line| {
                if check_match(line) {
                    record(idx);
                }
                true
            });
        }
        hits
    }

    /// Calls `f` with each visible line `>= start` (and `< end`) in order, context lines
    /// included, reading only those lines when they are few; `f` returns false to stop.
    fn for_each_visible_line(
        &self,
        start: usize,
        end: usize,
        mut f: impl FnMut(usize, &str) -> bool,
    ) {
        if self.has_context() {
            let view = self.filtered_view();
            let first = view.pos_of_line_or_next(start);
            for idx in (first..view.len())
                .filter_map(|p| view.line_at(p))
                .take_while(|&idx| idx < end)
            {
                if let Some(line) = self.get_line(idx) {
                    if !f(idx, &line) {
                        return;
                    }
                }
            }
        } else if self.is_filter_active() {
            let first = self.filtered_lines.partition_point(|&idx| idx < start);
            let visible = &self.filtered_lines[first..];
            if visible.len() * 4 < end.saturating_sub(start) {
                for &idx in visible.iter().take_while(|&&idx| idx < end) {
                    if let Some(line) = self.get_line(idx) {
                        if !f(idx, &line) {
                            return;
                        }
                    }
                }
            } else {
                let mut p = 0;
                self.scan_lines(start, end, |idx, line| {
                    while p < visible.len() && visible[p] < idx {
                        p += 1;
                    }
                    if p < visible.len() && visible[p] == idx {
                        return f(idx, line);
                    }
                    true
                });
            }
        } else {
            self.scan_lines(start, end, f);
        }
    }

    /// The multi-line search over the visible lines `>= start`: the first `limit` hits
    /// are listed with their last line, the others only counted.
    fn find_multiline_from(&self, re: &regex::Regex, start: usize, limit: usize) -> LineHits {
        let mut hits = LineHits::default();
        let (lo, total) = self.scope_line_bounds();
        let start = start.max(lo);
        if start >= total {
            return hits;
        }
        let scoped = !self.search_scope.is_all();
        let mut scanner = crate::multiline_search::Scanner::new(re);
        let mut record = |h: crate::multiline_search::Hit| {
            if scoped && !self.in_search_scope(h.first) {
                return true;
            }
            if hits.lines.len() < limit {
                hits.lines.push(h.first);
                hits.ends.push(h.last);
            }
            hits.total += 1;
            hits.last = Some(h.first);
            true
        };
        self.for_each_visible_line(start, total, |idx, line| {
            scanner.push(idx, line, &mut record)
        });
        scanner.finish(&mut record);
        hits.skipped = scanner.skipped;
        hits
    }

    /// Where a multi-line search refreshed from `start` must begin: early enough that a
    /// hit crossing into the new lines is found (64 visible lines before), and after the
    /// last hit kept, so none is found twice.
    fn multiline_rescan_start(&self, start: usize) -> usize {
        if start == 0 {
            return 0;
        }
        let view = self.filtered_view();
        let pos = view.pos_of_line_or_next(start);
        let mut from = view
            .line_at(pos.saturating_sub(crate::multiline_search::MAX_HIT_LINES))
            .unwrap_or(0)
            .min(start);
        let keep = self.search_matches.partition_point(|&l| l < from);
        if let Some(&end) = keep.checked_sub(1).and_then(|k| self.search_ends.get(k)) {
            from = from.max(end + 1);
        }
        from
    }

    /// Every visible line matching the active search, the ones past `MAX_SEARCH_MATCHES`
    /// included (those are counted, not listed). Byte hits in HEX view.
    pub fn search_total(&self) -> usize {
        if self.view_mode.is_bytes() {
            self.search_byte_matches.len()
        } else {
            self.search_total.max(self.search_matches.len())
        }
    }

    /// Whether the search matched more lines than it lists (see `MAX_SEARCH_MATCHES`).
    pub fn search_capped(&self) -> bool {
        !self.view_mode.is_bytes() && self.search_total > self.search_matches.len()
    }

    /// The part of the view the search covers.
    pub fn search_scope(&self) -> &SearchScope {
        &self.search_scope
    }

    /// Sets the search scope and runs the active search again over it. A `Time` scope
    /// times the stream first (in the background for a large file) and the search waits
    /// for it; a `Time` scope with both sides empty is the whole view. Returns whether
    /// each side of a `Time` scope parses (an empty side is open); on a failure nothing
    /// changes.
    pub fn set_search_scope(&mut self, scope: SearchScope) -> (bool, bool) {
        let scope = match scope {
            SearchScope::Time { from, to } if from.trim().is_empty() && to.trim().is_empty() => {
                SearchScope::All
            }
            scope => scope,
        };
        if let SearchScope::Time { from, to } = &scope {
            let (_, from_ok, _, to_ok) = self.parse_time_texts(from, to);
            // A search scope is fixed when it is set: a relative time would not slide.
            let (from_ok, to_ok) = (
                from_ok && !is_relative_time(from),
                to_ok && !is_relative_time(to),
            );
            if !(from_ok && to_ok) {
                return (from_ok, to_ok);
            }
        }
        self.search_scope_reset = false;
        if scope == self.search_scope {
            return (true, true);
        }
        let timed = matches!(scope, SearchScope::Time { .. });
        self.search_scope = scope;
        // The running search covered the old scope: its hits must not reach the new one,
        // and a timing scan must not wait for it.
        self.drop_search_job();
        if timed || (self.job.is_none() && self.timestamps_wanted) {
            self.request_timestamps();
        }
        let query = std::mem::take(&mut self.last_searched_query);
        if !query.is_empty() {
            self.update_search(&query);
        }
        (true, true)
    }

    /// Whether line `idx` lies inside the search scope.
    fn in_search_scope(&self, idx: usize) -> bool {
        match &self.search_scope {
            SearchScope::All => true,
            SearchScope::Lines { first, last } => idx >= *first && last.is_none_or(|l| idx <= l),
            SearchScope::Time { .. } => time_window_contains(
                self.line_timestamp(idx),
                self.scope_time.0,
                self.scope_time.1,
            ),
        }
    }

    /// Lines `lo..hi` a search has to look at: the scope's line range, else every line.
    fn scope_line_bounds(&self) -> (usize, usize) {
        let total = self.total_lines();
        match &self.search_scope {
            SearchScope::Lines { first, last } => (
                (*first).min(total),
                last.map_or(total, |l| l.saturating_add(1).min(total)),
            ),
            _ => (0, total),
        }
    }

    /// Bytes of the file a search covers, which decides between the UI thread and a job.
    fn search_bytes(&self) -> u64 {
        let (lo, hi) = self.scope_line_bounds();
        let offset = |line: usize| -> u64 {
            self.line_offsets
                .get(line)
                .map_or(self.source.len(), |&o| o)
        };
        offset(hi).saturating_sub(offset(lo))
    }

    /// Reads a `Time` scope on the display clock; the search runs only once the stream is
    /// timed (see `search_waits`), so the reference day is known.
    fn resolve_scope_time(&mut self) {
        if let SearchScope::Time { from, to } = &self.search_scope {
            let (from, _, to, _) = self.parse_time_texts(from, to);
            self.scope_time = (from, to);
        }
    }

    /// Forgets the line hits of the search, listed and counted.
    fn clear_search_hits(&mut self) {
        self.search_matches = Vec::new();
        self.search_ends = Vec::new();
        self.search_skipped = 0;
        self.search_total = 0;
        self.search_last_counted = 0;
        self.search_last_counted_exact = false;
        self.search_generation = self.search_generation.wrapping_add(1);
    }

    /// Whether a search must wait for the running scan: the index, a filter scan (search
    /// covers the visible lines), or a timestamp scan a time window depends on.
    fn search_waits(&self) -> bool {
        self.index_pending
            || self
                .job
                .as_ref()
                .map(|j| j.kind == ScanKind::Filter)
                .unwrap_or(false)
            || self.timestamps_hold_scans()
            || (matches!(self.search_scope, SearchScope::Time { .. })
                && !self.timestamps_complete())
    }

    /// Re-runs the active search over lines `>= start` after the buffer or the filter
    /// changed, keeping the current match on the same line whenever it still matches.
    fn refresh_search_from(&mut self, start: usize) {
        if self.last_searched_query.is_empty() {
            return;
        }
        // With context lines a match found from `start` on also shows the `N` lines
        // before it: they are searched again too.
        let start = self.context_start(start);
        // A multi-line hit may cross into the new lines: from before them.
        let start = if self.search_mode == SearchMode::Multiline {
            self.multiline_rescan_start(start)
        } else {
            start
        };
        if self.search_waits() {
            // Search follows the filter: rerun it when the index / filter / timing job ends.
            self.pending_search = true;
            return;
        }
        self.resolve_scope_time();
        if self.job.is_some() && start > 0 {
            self.pending_refresh_from =
                Some(self.pending_refresh_from.map_or(start, |p| p.min(start)));
            return;
        }
        let keep = self.search_matches.partition_point(|&idx| idx < start);
        // The counted hits the rescan replaces: those at or after `start`.
        let replaced = if start == 0 {
            Some(self.search_total)
        } else {
            counted_hits_from(
                start,
                keep,
                self.search_matches.len(),
                self.search_total,
                self.search_last_counted,
                self.search_last_counted_exact,
            )
        };
        let Some(replaced) = replaced else {
            // Capped, and the counted-only hits reach into the changed lines: which of
            // them were before `start` is not known, count everything again.
            self.refresh_search_from(0);
            return;
        };
        if start == 0 && self.search_bytes() > self.job_threshold_bytes {
            self.start_search_job();
            return;
        }
        let current_line = self.current_search_line();
        let current_byte = self.current_search_byte().map(|(off, _)| off);
        let query = std::mem::take(&mut self.last_searched_query);

        self.search_matches.truncate(keep);
        self.search_ends.truncate(keep);
        let remaining = MAX_SEARCH_MATCHES.saturating_sub(self.search_matches.len());
        let fresh = self.find_matches_from(&query, start, remaining);
        self.search_ends.extend(&fresh.ends);
        if start == 0 {
            self.search_skipped = fresh.skipped;
        } else {
            self.search_skipped += fresh.skipped;
        }
        self.search_total = self.search_total.saturating_sub(replaced) + fresh.total;
        match fresh.last {
            Some(last) => {
                self.search_last_counted = last;
                self.search_last_counted_exact = true;
            }
            None if replaced > 0 => {
                // The last counted hit was dropped: the one before it lies before `start`.
                self.search_last_counted = start.saturating_sub(1);
                self.search_last_counted_exact = false;
            }
            None => {}
        }
        self.search_matches.extend(fresh.lines);
        self.search_generation = self.search_generation.wrapping_add(1);

        // Byte matches: everything ending before the first changed byte is still valid
        let start_offset = self
            .line_offsets
            .get(start)
            .map(|&o| o as usize)
            .unwrap_or(0);
        let keep_bytes = self
            .search_byte_matches
            .partition_point(|&(off, len)| off + len <= start_offset);
        self.search_byte_matches.truncate(keep_bytes);
        let rescan_from = start_offset.saturating_sub(self.search_byte_max_len.saturating_sub(1));
        let remaining = MAX_BYTE_MATCHES.saturating_sub(self.search_byte_matches.len());
        let (fresh, max_len) = self.find_byte_matches_from(&query, rescan_from, remaining);
        self.search_byte_matches.extend(
            fresh
                .into_iter()
                .filter(|&(off, len)| off + len > start_offset),
        );
        self.search_byte_max_len = max_len;
        self.last_searched_query = query;

        let restore =
            |matches_len: usize, wanted: Option<usize>, position: Option<usize>| -> Option<usize> {
                if matches_len == 0 {
                    None
                } else {
                    match (wanted, position) {
                        (Some(_), Some(i)) => Some(i.min(matches_len - 1)),
                        _ => Some(0),
                    }
                }
            };
        self.current_match_idx = if self.view_mode.is_bytes() {
            let pos = current_byte.map(|off| {
                match self
                    .search_byte_matches
                    .binary_search_by_key(&off, |&(o, _)| o)
                {
                    Ok(i) | Err(i) => i,
                }
            });
            restore(self.search_byte_matches.len(), current_byte, pos)
        } else {
            let pos = current_line.map(|line| match self.search_matches.binary_search(&line) {
                Ok(i) | Err(i) => i,
            });
            restore(self.search_matches.len(), current_line, pos)
        };
    }

    /// Byte-level search used by the HEX view: the query is matched as ASCII text
    /// (case-insensitive) and, when it looks like a hex byte pattern (`0A 0D`, `0a0d`),
    /// as raw bytes as well. Returns `(matches, longest pattern length)`.
    fn find_byte_matches_from(
        &self,
        query: &str,
        start: usize,
        limit: usize,
    ) -> (Vec<(usize, usize)>, usize) {
        let mut matches = Vec::new();
        let trimmed = query.trim();
        let total = self.source.len() as usize;
        // A regex is matched on the text lines only, not on the bytes of the HEX view.
        if trimmed.is_empty()
            || limit == 0
            || start >= total
            || self.search_mode != SearchMode::Text
        {
            return (matches, 0);
        }

        let mut patterns: Vec<(Vec<u8>, bool)> = Vec::new(); // (bytes, case_insensitive)
        let text = trimmed.to_lowercase().into_bytes();
        if !text.is_empty() {
            patterns.push((text, true));
        }
        let no_spaces: String = trimmed
            .chars()
            .filter(|c| !c.is_whitespace() && *c != ':')
            .collect();
        if no_spaces.len() >= 2
            && no_spaces.len().is_multiple_of(2)
            && no_spaces.chars().all(|c| c.is_ascii_hexdigit())
        {
            let bytes: Vec<u8> = (0..no_spaces.len())
                .step_by(2)
                .filter_map(|i| u8::from_str_radix(&no_spaces[i..i + 2], 16).ok())
                .collect();
            if !bytes.is_empty() {
                patterns.push((bytes, false));
            }
        }
        let max_len = patterns.iter().map(|(p, _)| p.len()).max().unwrap_or(0);
        if max_len == 0 {
            return (matches, 0);
        }

        // Stream the file in chunks that overlap by `max_len - 1` bytes so no hit is missed
        // at a boundary; duplicates from the overlap are removed at the end.
        let overlap = max_len - 1;
        let mut chunk = vec![0u8; SCAN_CHUNK + overlap];
        let mut pos = start;
        'outer: while pos < total {
            let want = (total - pos).min(chunk.len());
            let n = match self.source.read_direct(pos as u64, &mut chunk[..want]) {
                Ok(n) if n > 0 => n,
                _ => break,
            };
            let haystack = &chunk[..n];
            // SIMD-accelerated byte-level search for HEX view:
            // Uses memmem::Finder for exact matches and memchr/memchr2 candidate scanning
            // for case-insensitive matches, avoiding O(N*M) linear window comparisons per chunk.
            for (pattern, ci) in &patterns {
                let n_len = pattern.len();
                if n_len > haystack.len() {
                    continue;
                }
                if !*ci {
                    let finder = memchr::memmem::Finder::new(pattern);
                    let mut cur = 0;
                    while cur <= haystack.len().saturating_sub(n_len) {
                        if let Some(rel) = finder.find(&haystack[cur..]) {
                            let i = cur + rel;
                            matches.push((pos + i, n_len));
                            if matches.len() >= limit * 2 {
                                break 'outer;
                            }
                            cur = i + 1;
                        } else {
                            break;
                        }
                    }
                } else {
                    let first_lower = pattern[0].to_ascii_lowercase();
                    let first_upper = first_lower.to_ascii_uppercase();

                    if n_len == 1 {
                        if first_lower == first_upper {
                            for rel in memchr::memchr_iter(first_lower, haystack) {
                                matches.push((pos + rel, 1));
                                if matches.len() >= limit * 2 {
                                    break 'outer;
                                }
                            }
                        } else {
                            let mut cur = 0;
                            while cur < haystack.len() {
                                if let Some(rel) =
                                    memchr::memchr2(first_lower, first_upper, &haystack[cur..])
                                {
                                    let i = cur + rel;
                                    matches.push((pos + i, 1));
                                    if matches.len() >= limit * 2 {
                                        break 'outer;
                                    }
                                    cur = i + 1;
                                } else {
                                    break;
                                }
                            }
                        }
                    } else {
                        let max_pos = haystack.len() - n_len;
                        let mut cur = 0;
                        if first_lower == first_upper {
                            while cur <= max_pos {
                                if let Some(rel) =
                                    memchr::memchr(first_lower, &haystack[cur..=max_pos])
                                {
                                    let i = cur + rel;
                                    if haystack[i..i + n_len].eq_ignore_ascii_case(pattern) {
                                        matches.push((pos + i, n_len));
                                        if matches.len() >= limit * 2 {
                                            break 'outer;
                                        }
                                    }
                                    cur = i + 1;
                                } else {
                                    break;
                                }
                            }
                        } else {
                            while cur <= max_pos {
                                if let Some(rel) = memchr::memchr2(
                                    first_lower,
                                    first_upper,
                                    &haystack[cur..=max_pos],
                                ) {
                                    let i = cur + rel;
                                    if haystack[i..i + n_len].eq_ignore_ascii_case(pattern) {
                                        matches.push((pos + i, n_len));
                                        if matches.len() >= limit * 2 {
                                            break 'outer;
                                        }
                                    }
                                    cur = i + 1;
                                } else {
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            if n < want || pos + n >= total {
                break;
            }
            pos += n - overlap;
        }
        matches.sort_unstable();
        matches.dedup();
        matches.truncate(limit);
        (matches, max_len)
    }

    /// Number of hits in the list the current view navigates (bytes in HEX, lines otherwise).
    pub fn active_match_count(&self) -> usize {
        if self.view_mode.is_bytes() {
            self.search_byte_matches.len()
        } else {
            self.search_matches.len()
        }
    }

    /// Switches the view and keeps the search cursor inside the list that view navigates.
    /// Switches soft wrapping for this stream. The viewport keeps its top row: the wrap
    /// anchor starts from the current top row and the scroll bar is re-synchronised.
    pub fn set_wrap_lines(&mut self, wrap: bool, top_row: usize) {
        if self.wrap_lines == wrap {
            return;
        }
        self.wrap_lines = wrap;
        self.wrap_dirty = true;
        self.wrap_anchor = WrapAnchor {
            row: top_row,
            within: 0.0,
        };
        self.wrap_virtual_offset = None;
        self.wrap_scroll_delta = 0.0;
        self.wrap_at_bottom = self.follow_tail;
        self.wrap_request = if self.follow_tail {
            Some(WrapScroll::Bottom)
        } else {
            None
        };
        self.rows_wrapped = Some(self.wraps_rows());
    }

    /// Whether the Text view wraps its rows: wrap is on and the rows are not columns.
    pub fn wraps_rows(&self) -> bool {
        self.wrap_lines
    }

    /// Called by the Text view each frame before it moves: when the rows switch between
    /// wrapped and one per line without `set_wrap_lines` (the column view turned on or
    /// off, a parser found or dropped), the top row is kept across the switch and a
    /// pending wrap request is dropped.
    pub fn sync_row_mode(&mut self, row_height: f32) {
        let wrapped = self.wraps_rows();
        let before = self.rows_wrapped.replace(wrapped);
        if before.is_none_or(|b| b == wrapped) {
            return;
        }
        if wrapped {
            let top = (self.current_scroll_y / row_height.max(1.0)).round() as usize;
            self.wrap_anchor = WrapAnchor {
                row: top,
                within: 0.0,
            };
            self.wrap_virtual_offset = None;
            self.wrap_scroll_delta = 0.0;
            self.wrap_at_bottom = self.follow_tail;
            self.wrap_request = self.follow_tail.then_some(WrapScroll::Bottom);
        } else {
            self.wrap_request = None;
            if !self.follow_tail {
                self.requested_scroll_y = Some(self.wrap_anchor.row as f32 * row_height);
            }
        }
    }

    /// Shows or hides this stream's line-number column; other streams keep theirs.
    pub fn set_show_line_numbers(&mut self, show: bool) {
        if self.show_line_numbers != show {
            self.show_line_numbers = show;
            self.view_columns_dirty = true;
        }
    }

    /// Shows or hides this stream's time delta column; other streams keep theirs.
    pub fn set_show_time_delta(&mut self, show: bool) {
        if self.show_time_delta != show {
            self.show_time_delta = show;
            self.view_columns_dirty = true;
        }
    }

    pub fn set_view_mode(&mut self, mode: ViewMode) {
        if mode == ViewMode::Markdown && self.markdown_too_large() {
            // Rendered Markdown needs the whole text in memory: stay in the current view.
            return;
        }
        if mode != ViewMode::Text {
            self.char_selection = None;
        }
        if matches!(mode, ViewMode::Hex | ViewMode::Markdown | ViewMode::Asm) {
            self.leave_context();
        }
        self.view_notice = None;
        // The current hit of the text view, carried to the same file bytes in HEX.
        let text_hit = if mode.is_bytes() && !self.view_mode.is_bytes() {
            self.current_search_line()
        } else {
            None
        };
        let entering_asm = mode == ViewMode::Asm && self.view_mode != ViewMode::Asm;
        let hex_place = (self.view_mode == ViewMode::Hex).then_some(self.hex_top_offset);
        self.view_mode = mode;
        if mode.is_bytes()
            && !self.last_searched_query.is_empty()
            && self.search_byte_matches.is_empty()
        {
            let (byte_matches, max_len) =
                self.find_byte_matches_from(&self.last_searched_query.clone(), 0, MAX_BYTE_MATCHES);
            self.search_byte_matches = byte_matches;
            self.search_byte_max_len = max_len;
        }
        if let Some(offset) = text_hit.and_then(|line| self.search_hit_file_offset(line)) {
            let pos = self
                .search_byte_matches
                .partition_point(|&(off, _)| off < offset);
            if let Some(&(off, _)) = self.search_byte_matches.get(pos) {
                self.current_match_idx = Some(pos);
                self.scroll_to_byte = Some(off);
                if entering_asm {
                    self.asm_enter(Some(off as u64));
                }
                return;
            }
        }
        if entering_asm {
            // From HEX the place it showed; else the place the view had, or the entry
            // point.
            self.asm_enter(hex_place.filter(|&o| o > 0));
        }
        let len = self.active_match_count();
        self.current_match_idx = match self.current_match_idx {
            _ if len == 0 => None,
            Some(i) if i < len => Some(i),
            _ => Some(0),
        };
    }

    /// File offset of the first hit of the search query in `line`. The hit is found in
    /// the text the view shows (without escape sequences in render and strip modes) and
    /// converted back through the removed sequences and the encoding, so HEX lands on
    /// the bytes of the word, not on a position shifted by the sequences before it.
    fn search_hit_file_offset(&self, line: usize) -> Option<usize> {
        let (start, len, truncated) = self.line_span(line)?;
        let matcher = self.matcher_for(&self.last_searched_query);
        let encoding = self.encoding;
        let strip = self.strips_ansi();
        self.source
            .read_with(start, len, |bytes| {
                let text = decode_content(bytes, encoding, truncated);
                let stripped = if strip {
                    crate::ansi::strip_with_map(&text)
                } else {
                    crate::ansi::Stripped {
                        text: text.clone(),
                        map: vec![(0, 0)],
                    }
                };
                let hit = matcher.ranges(&stripped.text, 1).first().map(|r| r.0);
                let raw = stripped.to_raw(hit?).min(text.len());
                let prefix = text.get(..raw)?;
                Some(start as usize + encoded_len(prefix, encoding))
            })
            .flatten()
    }

    /// Runs `f` on the ASM view with a reader over the file's bytes (the block cache).
    fn with_asm<R>(
        &mut self,
        f: impl FnOnce(&mut crate::disasm::AsmView, &dyn Fn(u64, usize) -> Vec<u8>, u64) -> R,
    ) -> R {
        let mut asm = std::mem::take(&mut self.asm);
        let size = self.file_size;
        let read = |at: u64, len: usize| {
            let len = len.min(size.saturating_sub(at) as usize);
            self.get_bytes(at as usize, len).unwrap_or_default()
        };
        let out = f(&mut asm, &read, size);
        self.asm = asm;
        out
    }

    /// Places the ASM view at `at`, else where it was, else at the entry point or 0.
    pub fn asm_enter(&mut self, at: Option<u64>) {
        self.with_asm(|asm, read, size| asm.enter(at, read, size));
    }

    /// The rows of an ASM screen `rows` high.
    pub fn asm_rows(&mut self, rows: usize) -> Vec<crate::disasm::AsmRow> {
        self.with_asm(|asm, read, size| asm.rows(read, size, rows))
    }

    /// Moves the ASM view `n` rows down (positive) or up (negative).
    pub fn asm_scroll(&mut self, n: isize) {
        self.with_asm(|asm, read, size| {
            if n >= 0 {
                asm.down(n as usize, read, size)
            } else {
                asm.up(n.unsigned_abs(), read, size)
            }
        });
    }

    /// Puts the end of the file on the last of `rows` rows (follow, End).
    pub fn asm_bottom(&mut self, rows: usize) {
        self.with_asm(|asm, read, size| asm.bottom(rows, read, size));
    }

    /// Goes to an offset, a `0x` address or `entry` (see `AsmView::go_to`).
    pub fn asm_go_to(&mut self, target: &str) -> bool {
        self.with_asm(|asm, read, size| asm.go_to(target, read, size))
    }

    /// The selected ASM rows as copied text.
    pub fn asm_selection_text(&mut self) -> Option<String> {
        self.with_asm(|asm, read, size| asm.selection_text(read, size))
    }

    /// Moves the ASM view to `at` and re-synchronises it on the instruction chain there
    /// (the scroll bar lands anywhere in the file).
    pub fn asm_seek(&mut self, at: u64) {
        self.with_asm(|asm, read, size| {
            if size == 0 {
                return;
            }
            asm.top = at.min(size - 1);
            if asm.top > 0 {
                asm.up(1, read, size);
                asm.down(1, read, size);
            }
        });
    }

    /// Sets the stream's ASM architecture (saved as `disasm_arch=`).
    pub fn set_disasm_arch(&mut self, arch: crate::disasm::Arch) {
        if self.asm.arch != arch {
            self.asm.arch = arch;
            self.asm_dirty = true;
        }
    }

    pub fn current_search_byte(&self) -> Option<(usize, usize)> {
        self.current_match_idx
            .and_then(|idx| self.search_byte_matches.get(idx).copied())
    }

    /// True when any byte match overlaps the HEX row `[row_start, row_end)`.
    pub fn hex_row_matches(&self, row_start: usize, row_end: usize) -> bool {
        let first = self
            .search_byte_matches
            .partition_point(|&(off, len)| off + len <= row_start);
        self.search_byte_matches[first..]
            .iter()
            .take_while(|&&(off, _)| off < row_end)
            .next()
            .is_some()
    }

    /// Text shown in Markdown mode: the buffer as UTF-8, converted from HTML when it looks
    /// like HTML. Cached per buffer generation so the conversion is not redone every frame.
    pub fn markdown_text(&mut self) -> &str {
        self.ensure_markdown_text();
        self.markdown_text_cache
            .as_ref()
            .map(|(_, s)| s.as_str())
            .unwrap_or("")
    }

    pub fn ensure_markdown_text(&mut self) {
        let generation = self.buffer_generation;
        if self
            .markdown_text_cache
            .as_ref()
            .map(|(g, _)| *g == generation)
            .unwrap_or(false)
        {
            return;
        }
        if self.markdown_too_large() {
            self.markdown_text_cache = Some((generation, String::new()));
            return;
        }
        let total = self.source.len() as usize;
        let mut bytes = vec![0u8; total];
        let n = self.source.read_direct(0, &mut bytes).unwrap_or(0);
        bytes.truncate(n);
        let mut raw = String::from_utf8_lossy(&bytes);
        if self.strips_ansi() && crate::ansi::has_escape(raw.as_bytes()) {
            // Line by line: an unterminated sequence must not swallow the next lines.
            raw = Cow::Owned(
                raw.split('\n')
                    .map(crate::ansi::strip)
                    .collect::<Vec<_>>()
                    .join("\n"),
            );
        }
        let text = if crate::html_converter::contains_html(&raw) {
            crate::html_converter::html_to_markdown(&raw)
        } else {
            raw.into_owned()
        };
        self.markdown_text_cache = Some((generation, text));
    }

    /// Rendered Markdown needs the whole text in memory: refused above `markdown_max_bytes`.
    pub fn markdown_too_large(&self) -> bool {
        self.source.len() > self.markdown_max_bytes
    }

    /// Updates the maximum allowed byte size for Markdown rendering.
    /// If the current view is Markdown and exceeds this threshold, flips back to Text mode.
    pub fn set_markdown_max_bytes(&mut self, max_bytes: u64) {
        self.markdown_max_bytes = max_bytes;
        self.markdown_text_cache = None;
        if self.view_mode == ViewMode::Markdown && self.markdown_too_large() {
            self.view_mode = ViewMode::Text;
        }
    }

    pub fn update_search(&mut self, query: &str) {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            if !self.search_matches.is_empty() || self.search_total > 0 {
                self.clear_search_hits();
            }
            self.search_byte_matches.clear();
            self.search_byte_max_len = 0;
            self.current_match_idx = None;
            self.last_searched_query.clear();
            return;
        }
        if trimmed == self.last_searched_query {
            return;
        }
        match SearchMatcher::build(trimmed, self.search_mode, self.search_case_sensitive) {
            Ok(m) => {
                self.search_matcher = Some(m);
                self.search_error = None;
            }
            Err(e) => {
                // The last valid query keeps its hits until this one is fixed.
                self.search_error = Some(e);
                return;
            }
        }
        self.last_searched_query = trimmed.to_string();
        if self.search_waits() {
            self.clear_search_hits();
            self.search_byte_matches = Vec::new();
            self.current_match_idx = None;
            self.pending_search = true;
            return;
        }
        self.resolve_scope_time();
        if self.search_bytes() > self.job_threshold_bytes {
            self.start_search_job();
            return;
        }
        // A small scope of a large file is searched here: a search job still running
        // over the whole file would add its hits to these.
        let dropped = self.drop_search_job();
        let hits = self.find_matches_from(trimmed, 0, MAX_SEARCH_MATCHES);
        self.search_ends = hits.ends;
        self.search_skipped = hits.skipped;
        self.search_matches = hits.lines;
        self.search_total = hits.total;
        self.search_last_counted = hits.last.unwrap_or(0);
        self.search_last_counted_exact = hits.last.is_some();
        self.search_generation = self.search_generation.wrapping_add(1);
        let (byte_matches, max_len) = self.find_byte_matches_from(trimmed, 0, MAX_BYTE_MATCHES);
        self.search_byte_matches = byte_matches;
        self.search_byte_max_len = max_len;
        self.current_match_idx = if self.active_match_count() > 0 {
            Some(0)
        } else {
            None
        };
        if dropped && self.timestamps_wanted {
            // A timing scan queued behind the dropped job starts now.
            self.request_timestamps();
        }
    }

    // ----- Statistics of a field (see `field_stats`) -----

    /// Opens (or changes) the Statistics of the stream: the values of `source` over the
    /// lines it shows, counted in the background.
    pub fn open_stats(
        &mut self,
        source: crate::field_stats::StatsSource,
        slice_choice: crate::field_stats::SliceChoice,
    ) {
        let top_n = self.stats.as_ref().map_or(20, |s| s.top_n);
        self.stats = Some(crate::field_stats::StatsState::new(
            source,
            slice_choice,
            top_n,
        ));
        self.poll_stats();
    }

    pub fn close_stats(&mut self) {
        self.stats = None;
    }

    /// The view changed from its first line (filters, parser, reload): the statistics
    /// count it again.
    fn restart_stats(&mut self) {
        if let Some(s) = self.stats.as_mut() {
            s.restart = true;
        }
    }

    // ----- Operations (see `operations`) -----

    /// Opens (or changes) the Operations of the stream: its entries grouped by the value
    /// of `source`, named by `name`, computed in the background.
    pub fn open_operations(
        &mut self,
        source: crate::field_stats::StatsSource,
        name: crate::operations::NameSource,
    ) {
        self.operations = Some(crate::operations::OpsState::new(source, name));
        self.poll_operations();
    }

    pub fn close_operations(&mut self) {
        self.operations = None;
    }

    /// The view changed from its first line (filters, parser, reload): the operations
    /// are computed again.
    fn restart_operations(&mut self) {
        if let Some(o) = self.operations.as_mut() {
            o.restart = true;
        }
    }

    /// Starts from scratch: a scan over the visible lines present now.
    fn start_operations(&mut self) {
        if !self.stats_view_settled(false) {
            return;
        }
        let visible = if self.is_filter_active() {
            VisibleSet::Lines(Arc::from(self.filtered_lines.as_slice()))
        } else {
            VisibleSet::All
        };
        let lines = self.stats_complete_lines();
        let (file, mut range) = self.full_scan_range();
        if lines < self.total_lines() {
            // Not the unterminated last line: it is added once complete.
            range.end_offset = self
                .line_offsets
                .get(lines)
                .copied()
                .unwrap_or(range.end_offset);
        }
        let Some(o) = self.operations.as_mut() else {
            return;
        };
        o.restart = false;
        o.failed = false;
        o.map = crate::operations::OpMap::default();
        o.covered = lines;
        o.last_ts = NO_TIMESTAMP;
        o.current = None;
        o.progress = 0.0;
        o.generation = o.generation.wrapping_add(1);
        o.job_generation = o.job_generation.wrapping_add(1);
        o.job = Some(ScanJob::spawn(
            o.job_generation,
            &file,
            range,
            JobSpec::Operations {
                source: o.source.clone(),
                name: o.name.clone(),
                visible,
            },
        ));
    }

    /// The timestamp and the operation id where a scan of `0..covered` ended, for the
    /// appended lines: read back from the last lines (an entry's first line gives the id
    /// its continuation lines belong to).
    fn operations_resume_point(&self, covered: usize) -> (i64, Option<Box<str>>) {
        const LOOK: usize = 1000;
        let parser = self.field_parser.clone();
        let mut ts = NO_TIMESTAMP;
        let mut id = None;
        let Some(o) = self.operations.as_ref() else {
            return (ts, id);
        };
        let filtered = self.is_filter_active();
        let mut scratch = crate::field_stats::Scratch::default();
        for idx in (covered.saturating_sub(LOOK)..covered).rev() {
            let Some(line) = self.get_line(idx) else {
                continue;
            };
            if ts == NO_TIMESTAMP {
                if let Some(t) = self.line_timestamp(idx).or_else(|| {
                    crate::fields::line_timestamp(
                        parser.as_deref(),
                        &line,
                        crate::timestamp::FormatHint::default(),
                    )
                    .map(|(ms, _)| ms)
                }) {
                    ts = t;
                }
            }
            if !crate::fields::is_continuation(parser.as_deref(), &line) {
                if !filtered || self.filtered_lines.binary_search(&idx).is_ok() {
                    id = o
                        .source
                        .with_value(parser.as_deref(), &line, &mut scratch, |v| {
                            v.filter(|v| !v.is_empty())
                                .map(|v| Box::from(crate::operations::kept_id(v)))
                        });
                }
                break;
            }
        }
        (ts, id)
    }

    /// Merges what the operations scan sent, and adds the visible lines appended since
    /// (a bounded number per poll).
    fn poll_operations(&mut self) {
        const APPEND_BATCH: usize = 20_000;
        let Some(o) = self.operations.as_mut() else {
            return;
        };
        if !o.restart && o.covered > self.line_offsets.len() {
            // Truncated or replaced.
            o.restart = true;
        }
        if o.restart {
            self.start_operations();
            return;
        }
        if let Some(job) = o.job.as_ref() {
            let mut finished = false;
            while let Some(batch) = job.try_recv() {
                match batch {
                    ScanBatch::Operations(part) => {
                        o.map.merge(*part);
                        o.generation = o.generation.wrapping_add(1);
                    }
                    ScanBatch::Progress(p) => o.progress = p,
                    ScanBatch::Done { .. } => finished = true,
                    ScanBatch::Failed => {
                        o.failed = true;
                        finished = true;
                    }
                    _ => {}
                }
            }
            if !finished {
                return;
            }
            o.job = None;
            o.progress = 1.0;
            o.generation = o.generation.wrapping_add(1);
            let covered = o.covered;
            let (ts, id) = self.operations_resume_point(covered);
            if let Some(o) = self.operations.as_mut() {
                o.last_ts = ts;
                o.current = id;
            }
        }
        // Lines appended after the scan started, once the filters placed them.
        if !self.stats_view_settled(true) {
            return;
        }
        let Some(mut o) = self.operations.take() else {
            return;
        };
        let from = o.covered;
        let to = self.stats_complete_lines().min(from + APPEND_BATCH);
        if from < to {
            let filtered = self.is_filter_active();
            let parser = self.field_parser.clone();
            let window = self.level_window();
            let mut scratch = crate::field_stats::Scratch::default();
            let mut spans = crate::fields::FieldSpans::new();
            for idx in from..to {
                let Some(line) = self.get_line(idx) else {
                    continue;
                };
                // Timed as the scan does: its own timestamp, else the one above.
                let own = self.line_timestamp(idx).or_else(|| {
                    crate::fields::line_timestamp(
                        parser.as_deref(),
                        &line,
                        crate::timestamp::FormatHint::default(),
                    )
                    .map(|(ms, _)| ms)
                });
                if let Some(ts) = own {
                    o.last_ts = ts;
                }
                if filtered && self.filtered_lines.binary_search(&idx).is_err() {
                    continue;
                }
                let level = crate::fields::line_level(parser.as_deref(), &line, window) as u8;
                let ts = o.last_ts;
                if crate::fields::is_continuation(parser.as_deref(), &line) {
                    match o.current.as_deref() {
                        Some(id) => o.map.add_continuation(id, idx, ts, level),
                        None => o.map.add_other(),
                    }
                    continue;
                }
                let crate::operations::OpsState {
                    source,
                    name,
                    map,
                    current,
                    ..
                } = &mut o;
                source.with_value(parser.as_deref(), &line, &mut scratch, |v| match v {
                    Some(id) if !id.is_empty() => {
                        let id = crate::operations::kept_id(id);
                        map.add_entry(
                            id,
                            || name.name_of(parser.as_deref(), &line, &mut spans),
                            idx,
                            ts,
                            level,
                        );
                        *current = Some(Box::from(id));
                    }
                    _ => {
                        map.add_other();
                        *current = None;
                    }
                });
            }
            o.covered = to;
            o.generation = o.generation.wrapping_add(1);
        }
        self.operations = Some(o);
    }

    // ----- Patterns (see `patterns`) -----

    /// Opens the Patterns of the stream: its entries grouped by template, learnt and
    /// counted in the background.
    pub fn open_patterns(&mut self) {
        if self.patterns.is_none() {
            self.patterns = Some(crate::patterns::PatternState::new());
        }
        self.poll_patterns();
    }

    /// Closes the Patterns: the pattern filter, whose patterns go with them, is cleared.
    pub fn close_patterns(&mut self) {
        self.patterns = None;
        self.pattern_filter_dropped = false;
        self.set_pattern_filter(Vec::new(), Vec::new());
    }

    /// A key of what the patterns are learnt over: every filter but the pattern filter,
    /// the time window, the hidden lines, the parser and the context lines.
    fn pattern_scope_key(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.include_terms.hash(&mut h);
        self.exclude_terms.hash(&mut h);
        self.filter_case_sensitive.hash(&mut h);
        self.filter_is_regex.hash(&mut h);
        self.filter_expr_mode.hash(&mut h);
        self.filter_expr.hash(&mut h);
        (self.min_level as u8).hash(&mut h);
        self.show_unknown_levels.hash(&mut h);
        self.time_from.hash(&mut h);
        self.time_to.hash(&mut h);
        self.hidden.hash(&mut h);
        self.global_filter
            .as_ref()
            .map(|g| Arc::as_ptr(g) as usize)
            .hash(&mut h);
        self.parser_generation.hash(&mut h);
        self.context_lines.hash(&mut h);
        self.has_context().hash(&mut h);
        h.finish()
    }

    /// The pattern filter in place: the patterns shown, and those hidden.
    pub fn pattern_filter(&self) -> Option<&crate::patterns::PatternFilter> {
        self.pattern_filter.as_deref()
    }

    /// Shows only the entries of the `include` patterns (all when empty) that are in no
    /// `exclude` one, classified on the tree the Patterns tab shows; both empty clear it.
    pub fn set_pattern_filter(&mut self, mut include: Vec<u32>, mut exclude: Vec<u32>) {
        include.sort_unstable();
        include.dedup();
        exclude.sort_unstable();
        exclude.dedup();
        // The ids the tab shows may be newer than the tree last published.
        if let Some(p) = self.patterns.as_mut() {
            p.publish();
        }
        let snapshot = self.patterns.as_ref().and_then(|p| p.snapshot.clone());
        let next = match snapshot {
            Some(drain) if !include.is_empty() || !exclude.is_empty() => {
                Some(Arc::new(crate::patterns::PatternFilter {
                    drain,
                    include,
                    exclude,
                }))
            }
            _ => None,
        };
        if next.is_none() && self.pattern_filter.is_none() {
            return;
        }
        self.pattern_filter = next;
        self.pattern_filter_dropped = false;
        self.refresh_filters();
    }

    /// The view changed from its first line: unless only the pattern filter changed (or
    /// a refresh of it was deferred), the patterns are learnt again, and a pattern filter,
    /// whose ids belong to the old tree, is cleared (said by the chip). New content
    /// (`reload`) always learns again.
    fn restart_patterns(&mut self, reload: bool) {
        if !reload && self.pattern_scope == Some(self.pattern_scope_key()) {
            return;
        }
        if self.pattern_filter.take().is_some() {
            self.pattern_filter_dropped = true;
            self.filter = self.build_filter();
        }
        if let Some(p) = self.patterns.as_mut() {
            p.restart = true;
        }
    }

    /// The visible lines a pattern scan covers.
    fn patterns_visible(&self) -> VisibleSet {
        if self.is_filter_active() {
            VisibleSet::Lines(Arc::from(self.filtered_lines.as_slice()))
        } else {
            VisibleSet::All
        }
    }

    /// The scan range of the first `lines` lines.
    fn patterns_range(&self, lines: usize) -> (PathBuf, ScanRange) {
        let (file, mut range) = self.full_scan_range();
        if lines < self.total_lines() {
            range.end_offset = self
                .line_offsets
                .get(lines)
                .copied()
                .unwrap_or(range.end_offset);
        }
        (file, range)
    }

    /// Starts learning from scratch over the visible lines present now.
    fn start_patterns(&mut self) {
        if !self.stats_view_settled(false) {
            return;
        }
        let visible = self.patterns_visible();
        let lines = self.stats_complete_lines();
        let (file, range) = self.patterns_range(lines);
        self.pattern_scope = Some(self.pattern_scope_key());
        let Some(p) = self.patterns.as_mut() else {
            return;
        };
        p.restart = false;
        p.learnt = None;
        p.tree_generation = p.tree_generation.wrapping_add(1);
        p.failed = false;
        p.counting = false;
        p.drain = crate::patterns::Drain::new();
        p.snapshot = None;
        p.counts = crate::patterns::PatternCounts::new(crate::patterns::Axis::new(false, 0, 0));
        p.covered = lines;
        p.parent_visible = false;
        p.progress = 0.0;
        p.dirty = false;
        p.generation = p.generation.wrapping_add(1);
        p.job_generation = p.job_generation.wrapping_add(1);
        p.job = Some(ScanJob::spawn(
            p.job_generation,
            &file,
            range,
            JobSpec::Patterns {
                count: None,
                visible,
            },
        ));
    }

    /// Learnt: counts every entry on the finished tree, over the same lines.
    fn start_pattern_counts(&mut self, drain: crate::patterns::Drain) {
        let axis = match self.stats_time_span() {
            Some((first, last)) => crate::patterns::Axis::new(true, first, last),
            None => crate::patterns::Axis::new(false, 0, self.total_lines() as i64),
        };
        let visible = self.patterns_visible();
        let Some(lines) = self.patterns.as_ref().map(|p| p.covered) else {
            return;
        };
        let (file, range) = self.patterns_range(lines);
        let parent_visible = lines > 0 && self.is_line_visible(lines - 1);
        let last_ts = lines
            .checked_sub(1)
            .and_then(|l| self.line_timestamp(l))
            .unwrap_or(NO_TIMESTAMP);
        let Some(p) = self.patterns.as_mut() else {
            return;
        };
        let snapshot = Arc::new(drain.clone());
        p.drain = drain;
        p.tree_generation = p.tree_generation.wrapping_add(1);
        p.snapshot = Some(snapshot.clone());
        p.published = std::time::Instant::now();
        p.counts = crate::patterns::PatternCounts::new(axis);
        p.last_ts = last_ts;
        p.parent_visible = parent_visible;
        p.counting = true;
        p.progress = 0.0;
        p.generation = p.generation.wrapping_add(1);
        p.job_generation = p.job_generation.wrapping_add(1);
        p.job = Some(ScanJob::spawn(
            p.job_generation,
            &file,
            range,
            JobSpec::Patterns {
                count: Some((snapshot, axis)),
                visible,
            },
        ));
    }

    /// Takes what the pattern scans sent, and learns and counts the visible entries
    /// appended since (a bounded number per poll).
    fn poll_patterns(&mut self) {
        const APPEND_BATCH: usize = 5_000;
        const PUBLISH: std::time::Duration = std::time::Duration::from_millis(500);
        let Some(p) = self.patterns.as_mut() else {
            return;
        };
        if !p.restart && p.covered > self.line_offsets.len() {
            // Truncated or replaced.
            p.restart = true;
        }
        if p.restart {
            self.start_patterns();
            return;
        }
        if let Some(job) = p.job.as_ref() {
            let mut finished = false;
            while let Some(batch) = job.try_recv() {
                match batch {
                    // Kept in the state: `Done` may come with a later poll.
                    ScanBatch::PatternTree(tree) => p.learnt = Some(*tree),
                    ScanBatch::PatternCounts(part) => {
                        p.counts.merge(*part);
                        p.generation = p.generation.wrapping_add(1);
                    }
                    ScanBatch::Progress(f) => p.progress = f,
                    ScanBatch::Done { .. } => finished = true,
                    ScanBatch::Failed => {
                        p.failed = true;
                        finished = true;
                    }
                    _ => {}
                }
            }
            if !finished {
                return;
            }
            p.job = None;
            p.progress = 1.0;
            p.generation = p.generation.wrapping_add(1);
            if let Some(tree) = p.learnt.take().filter(|_| !p.failed) {
                self.start_pattern_counts(tree);
                return;
            }
            p.counting = false;
        }
        // Entries appended after the scans started, once the filters placed them.
        if !self.stats_view_settled(true) {
            return;
        }
        if self.patterns.as_ref().is_none_or(|p| p.snapshot.is_none()) {
            return;
        }
        // Out of the engine while it reads lines: learnt and counted in place.
        let Some(mut p) = self.patterns.take() else {
            return;
        };
        let from = p.covered;
        let to = self.stats_complete_lines().min(from + APPEND_BATCH);
        if from < to {
            let parser = self.field_parser.clone();
            // The patterns are learnt over what the other filters show; with a pattern
            // filter the entries are counted on its tree, as it shows them.
            let filter_tree = self.pattern_filter.as_ref().map(|f| f.drain.clone());
            let base = filter_tree
                .is_some()
                .then(|| self.filter.clone().with_patterns(None));
            let filtered = self.is_filter_active();
            let timed = p.counts.axis.timed;
            let mut scratch = crate::patterns::Scratch::default();
            let mut learnt_any = false;
            for idx in from..to {
                let Some(line) = self.get_line(idx) else {
                    continue;
                };
                // Its own timestamp (the cache may not hold it), else the one above.
                let own = self.line_timestamp(idx).or_else(|| {
                    crate::fields::line_timestamp(
                        parser.as_deref(),
                        &line,
                        crate::timestamp::FormatHint::default(),
                    )
                    .map(|(ms, _)| ms)
                });
                if let Some(ts) = own {
                    p.last_ts = ts;
                }
                let continuation = crate::fields::is_continuation(parser.as_deref(), &line);
                let visible = match &base {
                    Some(spec) => {
                        let (v, next) = spec.visible_in_sequence(&line, p.parent_visible);
                        p.parent_visible = next;
                        v && self.in_time_range(idx) && !self.is_hidden(idx)
                    }
                    None => {
                        let v = !filtered || self.filtered_lines.binary_search(&idx).is_ok();
                        if !continuation {
                            p.parent_visible = v;
                        }
                        v
                    }
                };
                if visible && !continuation {
                    p.drain.learn(&line, &mut scratch);
                    // Counted as the filter and the counting scan assign it.
                    let id = match &filter_tree {
                        Some(tree) => tree.classify(&line, &mut scratch),
                        None => p.drain.classify(&line, &mut scratch),
                    };
                    let ts = if timed { p.last_ts } else { NO_TIMESTAMP };
                    p.counts.add(id, idx, ts);
                    learnt_any = true;
                }
            }
            if learnt_any {
                p.dirty = true;
                p.tree_generation = p.tree_generation.wrapping_add(1);
                p.generation = p.generation.wrapping_add(1);
            }
            p.covered = to;
        }
        if p.published.elapsed() >= PUBLISH {
            p.publish();
        }
        self.patterns = Some(p);
    }

    // ----- Explain a span of the timeline (see `spike`) -----

    /// Explains `span` (milliseconds of the cache clock, both ends included) against
    /// `baseline`: opens or replaces the stream's comparison, counted in the background.
    pub fn explain_span(
        &mut self,
        span: (i64, i64),
        baseline: crate::spike::Baseline,
        only_filtered: bool,
    ) {
        let (a, b) = (span.0.min(span.1), span.0.max(span.1));
        let estimate = self.histogram_count_outside(a, b, baseline);
        let sides = crate::spike::Sides {
            span: (a, b),
            baseline,
            sample: crate::spike::sample_for(estimate),
        };
        let generation = self.explain.as_ref().map_or(0, |e| e.job_generation);
        let mut state = crate::spike::ExplainState::new(sides, only_filtered);
        state.job_generation = generation;
        self.explain = Some(state);
        self.start_explain();
    }

    /// Runs the comparison again (Recompute, or another baseline or scope).
    pub fn recompute_explain(&mut self, baseline: crate::spike::Baseline, only_filtered: bool) {
        if let Some(span) = self.explain.as_ref().map(|e| e.sides.span) {
            self.explain_span(span, baseline, only_filtered);
        }
    }

    pub fn close_explain(&mut self) {
        self.explain = None;
    }

    /// The span typed in the time range popup, a missing side reaching the first or last
    /// timestamp; false when a side cannot be read.
    pub fn explain_texts(&mut self, from: &str, to: &str) -> bool {
        let (f, f_ok, t, t_ok) = self.parse_time_texts(from, to);
        if !f_ok || !t_ok {
            return false;
        }
        let span = self.time_histogram().span();
        let a = f.or(span.map(|s| s.0));
        let b = t.or(span.map(|s| s.1 - 1));
        match (a, b) {
            (Some(a), Some(b)) => {
                self.explain_request = Some((a, b));
                true
            }
            _ => false,
        }
    }

    /// About how many timed lines fall in the baseline of `[a, b]`, from the histogram
    /// (every line when the histogram is not built).
    fn histogram_count_outside(&self, a: i64, b: i64, baseline: crate::spike::Baseline) -> u64 {
        let h = self.time_histogram();
        if h.is_empty() {
            return self.total_lines() as u64;
        }
        let len = b - a + 1;
        let (lo, hi) = match baseline {
            crate::spike::Baseline::Rest => (i64::MIN, i64::MAX),
            crate::spike::Baseline::Preceding => (a - len, a - 1),
        };
        let first = h.first_bucket() * h.bucket_ms();
        (0..h.len())
            .filter(|&i| {
                let start = first + i as i64 * h.bucket_ms();
                let end = start + h.bucket_ms() - 1;
                end >= lo && start <= hi && !(start >= a && end <= b)
            })
            .filter_map(|i| h.bucket(i))
            .map(|c| c.iter().map(|&n| n as u64).sum::<u64>())
            .sum()
    }

    fn start_explain(&mut self) {
        let only = self.explain.as_ref().is_some_and(|e| e.only_filtered);
        let visible = if only && self.is_filter_active() {
            VisibleSet::Lines(Arc::from(self.filtered_lines.as_slice()))
        } else {
            VisibleSet::All
        };
        let (file, range) = self.full_scan_range();
        let Some(e) = self.explain.as_mut() else {
            return;
        };
        e.job_generation = e.job_generation.wrapping_add(1);
        e.progress = 0.0;
        e.result = None;
        e.failed = false;
        e.stale = false;
        e.generation = e.generation.wrapping_add(1);
        e.job = Some(ScanJob::spawn(
            e.job_generation,
            &file,
            range,
            JobSpec::Explain {
                sides: e.sides,
                visible,
            },
        ));
    }

    fn poll_explain(&mut self) {
        let Some(e) = self.explain.as_mut() else {
            return;
        };
        let Some(job) = e.job.as_ref() else {
            return;
        };
        let mut finished = false;
        while let Some(batch) = job.try_recv() {
            match batch {
                ScanBatch::Explain(result) => {
                    e.result = Some(*result);
                    e.generation = e.generation.wrapping_add(1);
                }
                ScanBatch::Progress(p) => e.progress = p,
                ScanBatch::Done { .. } => finished = true,
                ScanBatch::Failed => {
                    e.failed = true;
                    finished = true;
                }
                _ => {}
            }
        }
        if finished {
            e.job = None;
            e.progress = 1.0;
            e.generation = e.generation.wrapping_add(1);
        }
    }

    // ----- Numeric fields plotted over the timeline (see `plot`) -----

    /// The plotted fields.
    pub fn plots(&self) -> &[crate::plot::PlotSpec] {
        &self.plots
    }

    /// Plots `specs` (at most `MAX_PLOTS`), counted again in the background.
    pub fn set_plots(&mut self, mut specs: Vec<crate::plot::PlotSpec>) {
        specs.truncate(crate::plot::MAX_PLOTS);
        if specs == self.plots {
            return;
        }
        self.plots = specs;
        self.timeline_dirty = true;
        if self.plots.is_empty() {
            self.plot = None;
        } else {
            self.plot.get_or_insert_with(Default::default).restart = true;
            self.poll_plots();
        }
    }

    /// Plots field `key` (average per bucket) beside the others; false when it is plotted
    /// already or three are.
    pub fn add_plot(&mut self, key: &str) -> bool {
        if self.plots.iter().any(|p| p.key == key) || self.plots.len() >= crate::plot::MAX_PLOTS {
            return false;
        }
        let mut specs = self.plots.clone();
        specs.push(crate::plot::PlotSpec {
            key: key.to_string(),
            stat: crate::plot::PlotStat::Avg,
        });
        self.set_plots(specs);
        true
    }

    pub fn remove_plot(&mut self, key: &str) {
        let specs = self
            .plots
            .iter()
            .filter(|p| p.key != key)
            .cloned()
            .collect();
        self.set_plots(specs);
    }

    /// What field `key` draws per bucket.
    pub fn set_plot_stat(&mut self, key: &str, stat: crate::plot::PlotStat) {
        let specs = self
            .plots
            .iter()
            .map(|p| crate::plot::PlotSpec {
                key: p.key.clone(),
                stat: if p.key == key { stat } else { p.stat },
            })
            .collect();
        self.set_plots(specs);
    }

    fn restart_plots(&mut self) {
        if let Some(p) = self.plot.as_mut() {
            p.restart = true;
        }
    }

    fn start_plots(&mut self) {
        if !self.stats_view_settled(false) {
            return;
        }
        let visible = if self.is_filter_active() {
            VisibleSet::Lines(Arc::from(self.filtered_lines.as_slice()))
        } else {
            VisibleSet::All
        };
        let lines = self.stats_complete_lines();
        let (file, range) = self.patterns_range(lines);
        let specs = self.plots.clone();
        let Some(p) = self.plot.as_mut() else {
            return;
        };
        p.restart = false;
        let parser = self.field_parser.clone();
        p.series = specs
            .iter()
            .map(|spec| {
                let bare = crate::fields::field_unit(parser.as_deref(), &spec.key);
                crate::plot::Series::new(spec.clone()).with_bare(bare)
            })
            .collect();
        p.covered = lines;
        p.last_ts = NO_TIMESTAMP;
        p.progress = 0.0;
        p.generation = p.generation.wrapping_add(1);
        p.job_generation = p.job_generation.wrapping_add(1);
        p.job = Some(ScanJob::spawn(
            p.job_generation,
            &file,
            range,
            JobSpec::Plot { specs, visible },
        ));
    }

    /// Takes the series a plot scan sent, and adds the visible lines appended since (a
    /// bounded number per poll).
    fn poll_plots(&mut self) {
        const APPEND_BATCH: usize = 5_000;
        let Some(p) = self.plot.as_mut() else {
            return;
        };
        if !p.restart && p.covered > self.line_offsets.len() {
            p.restart = true;
        }
        if p.restart {
            self.start_plots();
            return;
        }
        if let Some(job) = p.job.as_ref() {
            let mut finished = false;
            while let Some(batch) = job.try_recv() {
                match batch {
                    ScanBatch::Plot(series) => p.series = series,
                    ScanBatch::Progress(f) => p.progress = f,
                    ScanBatch::Done { .. } | ScanBatch::Failed => finished = true,
                    _ => {}
                }
            }
            if !finished {
                return;
            }
            p.job = None;
            p.progress = 1.0;
            p.generation = p.generation.wrapping_add(1);
            // The appended lines inherit the time of the last line scanned.
            let covered = p.covered;
            let last = covered.checked_sub(1).and_then(|l| {
                self.line_timestamp(l).or_else(|| {
                    let line = self.get_line(l)?;
                    crate::fields::line_timestamp(
                        self.field_parser.as_deref(),
                        &line,
                        crate::timestamp::FormatHint::default(),
                    )
                    .map(|(ms, _)| ms)
                })
            });
            if let Some(p) = self.plot.as_mut() {
                p.last_ts = last.unwrap_or(NO_TIMESTAMP);
            }
        }
        if !self.stats_view_settled(true) {
            return;
        }
        let Some(mut p) = self.plot.take() else {
            return;
        };
        let from = p.covered;
        let to = self.stats_complete_lines().min(from + APPEND_BATCH);
        if from < to {
            let parser = self.field_parser.clone();
            let filtered = self.is_filter_active();
            crate::fields::with_spans(|spans| {
                for idx in from..to {
                    let Some(line) = self.get_line(idx) else {
                        continue;
                    };
                    // Timed as the scan does: its own timestamp (the cache may not hold
                    // it, the histogram being closed), else the one above.
                    let own = self.line_timestamp(idx).or_else(|| {
                        crate::fields::line_timestamp(
                            parser.as_deref(),
                            &line,
                            crate::timestamp::FormatHint::default(),
                        )
                        .map(|(ms, _)| ms)
                    });
                    if let Some(ts) = own {
                        p.last_ts = ts;
                    }
                    if filtered && self.filtered_lines.binary_search(&idx).is_err() {
                        continue;
                    }
                    let Some(parser) = parser.as_deref() else {
                        continue;
                    };
                    crate::fields::scan(parser, &line, spans);
                    for series in &mut p.series {
                        if let Some(f) = spans.get(&line, &series.spec.key) {
                            series.add(p.last_ts, &f.value());
                        }
                    }
                }
            });
            p.covered = to;
            p.generation = p.generation.wrapping_add(1);
        }
        self.plot = Some(p);
    }

    // ----- Queries (see `query`) -----

    /// Runs `text` over the lines the stream shows now, in the background. A query that
    /// does not parse fails at once (the error is the result).
    pub fn run_query(&mut self, text: &str) {
        let parsed = crate::query::Query::parse(
            text,
            self.field_parser.is_some(),
            self.filter_case_sensitive,
            self.filter_is_regex,
        );
        let generation = self
            .query
            .as_ref()
            .map_or(0, |q| q.generation.wrapping_add(1));
        let mut state = QueryState {
            text: text.to_string(),
            job: None,
            pending: None,
            progress: 0.0,
            result: None,
            generation,
        };
        match parsed {
            Err(e) => state.result = Some(Err(e)),
            Ok(q) => state.pending = Some(Arc::new(q)),
        }
        self.query = Some(state);
        self.poll_query();
    }

    /// Stops a running query (the result stays empty).
    pub fn stop_query(&mut self) {
        if let Some(q) = self.query.as_mut() {
            q.job = None;
            q.pending = None;
        }
    }

    /// Starts a query waiting for the view, and takes the result of a finished one.
    fn poll_query(&mut self) {
        let Some(q) = self.query.as_ref() else {
            return;
        };
        if q.job.is_none() {
            // A query waits for the view to settle; the visible set is copied only then.
            if q.pending.is_none() || !self.stats_view_settled(false) {
                return;
            }
            let visible = if self.is_filter_active() {
                VisibleSet::Lines(Arc::from(self.filtered_lines.as_slice()))
            } else {
                VisibleSet::All
            };
            let (file, range) = self.full_scan_range();
            let Some(q) = self.query.as_mut() else {
                return;
            };
            if let Some(query) = q.pending.take() {
                q.progress = 0.0;
                q.job = Some(ScanJob::spawn(
                    q.generation,
                    &file,
                    range,
                    JobSpec::Query { query, visible },
                ));
            }
            return;
        }
        let Some(q) = self.query.as_mut() else {
            return;
        };
        let Some(job) = q.job.as_ref() else {
            return;
        };
        let mut done = false;
        while let Some(batch) = job.try_recv() {
            match batch {
                ScanBatch::Progress(p) => q.progress = p,
                ScanBatch::Query(result) => {
                    q.result = Some(*result);
                    done = true;
                }
                ScanBatch::Failed => {
                    q.result = Some(Err(crate::query::QueryError {
                        stage: 0,
                        pos: 0,
                        key: "query_err_read",
                        detail: String::new(),
                    }));
                    done = true;
                }
                _ => {}
            }
        }
        if done {
            q.job = None;
            q.progress = 1.0;
            q.generation = q.generation.wrapping_add(1);
        }
    }

    /// A reload while a query reads the file: it stops, and says why.
    fn cancel_query_on_reload(&mut self) {
        if let Some(q) = self.query.as_mut() {
            if q.job.take().is_some() || q.pending.take().is_some() {
                q.result = Some(Err(crate::query::QueryError {
                    stage: 0,
                    pos: 0,
                    key: "query_err_reloaded",
                    detail: String::new(),
                }));
                q.generation = q.generation.wrapping_add(1);
            }
        }
    }

    /// First and last timestamps of the stream, read from its first and last lines (out
    /// of order lines before them are left out of the slices; later ones add slices).
    fn stats_time_span(&self) -> Option<(i64, i64)> {
        const LOOK: usize = 1000;
        let total = self.total_lines();
        let parser = self.field_parser.as_deref();
        let read = |idx: usize| {
            let line = self.get_line(idx)?;
            crate::fields::line_timestamp(parser, &line, crate::timestamp::FormatHint::default())
                .map(|(ms, _)| ms)
        };
        let first = (0..total.min(LOOK)).find_map(read)?;
        let last = (total.saturating_sub(LOOK)..total).rev().find_map(read)?;
        Some((first, last.max(first)))
    }

    /// Whether the visible set is complete: no index or filter scan running, and no
    /// filter refresh waiting (for the appended lines too with `appended`).
    fn stats_view_settled(&self, appended: bool) -> bool {
        let scanning = self.index_pending
            || self
                .job
                .as_ref()
                .is_some_and(|j| matches!(j.kind, ScanKind::Filter | ScanKind::Index));
        let waiting = self.is_filter_active()
            && (self.pending_filter || (appended && self.pending_refresh_from.is_some()));
        !scanning && !waiting
    }

    /// The lines whose counts are final: an unterminated last line may still grow.
    fn stats_complete_lines(&self) -> usize {
        let total = self.total_lines();
        if total > 0 && !self.last_line_complete() {
            total - 1
        } else {
            total
        }
    }

    /// Starts counting from scratch: a scan over the visible lines present now.
    fn start_stats(&mut self) {
        use crate::field_stats::{SliceChoice, Slices};
        if !self.stats_view_settled(false) {
            // The visible set is still being built: wait for it.
            return;
        }
        let span = match self.stats.as_ref().map(|s| s.slice_choice) {
            Some(SliceChoice::Off) | None => None,
            Some(_) => self.stats_time_span(),
        };
        let visible = if self.is_filter_active() {
            VisibleSet::Lines(Arc::from(self.filtered_lines.as_slice()))
        } else {
            VisibleSet::All
        };
        let lines = self.stats_complete_lines();
        let (file, mut range) = self.full_scan_range();
        if lines < self.total_lines() {
            // Not the unterminated last line: it is counted once complete.
            range.end_offset = self
                .line_offsets
                .get(lines)
                .copied()
                .unwrap_or(range.end_offset);
        }
        let Some(s) = self.stats.as_mut() else {
            return;
        };
        let slices = match (s.slice_choice, span) {
            (SliceChoice::Auto, Some((a, b))) => Slices::auto(a, b),
            (SliceChoice::Width(w), Some((a, b))) => {
                Slices::with_width(a, b, w).or_else(|| Slices::auto(a, b))
            }
            _ => None,
        };
        s.restart = false;
        s.failed = false;
        s.result = crate::field_stats::FieldStats::new(slices)
            .with_bare(s.source.bare_unit(self.field_parser.as_deref()));
        s.covered = lines;
        s.last_ts = span.map_or(NO_TIMESTAMP, |(_, last)| last);
        s.progress = 0.0;
        s.generation = s.generation.wrapping_add(1);
        s.job_generation = s.job_generation.wrapping_add(1);
        s.job = Some(ScanJob::spawn(
            s.job_generation,
            &file,
            range,
            JobSpec::FieldStats {
                source: s.source.clone(),
                visible,
                slices,
            },
        ));
    }

    /// Merges what the statistics scan sent, and counts the visible lines appended since
    /// (a bounded number per poll).
    fn poll_stats(&mut self) {
        const APPEND_BATCH: usize = 20_000;
        let Some(s) = self.stats.as_mut() else {
            return;
        };
        if !s.restart && s.covered > self.line_offsets.len() {
            // Truncated or replaced.
            s.restart = true;
        }
        if s.restart {
            self.start_stats();
            return;
        }
        if let Some(job) = s.job.as_ref() {
            let mut finished = false;
            while let Some(batch) = job.try_recv() {
                match batch {
                    ScanBatch::Stats(part) => {
                        s.result.merge(*part);
                        s.generation = s.generation.wrapping_add(1);
                    }
                    ScanBatch::Progress(p) => s.progress = p,
                    ScanBatch::Done { .. } => finished = true,
                    ScanBatch::Failed => {
                        s.failed = true;
                        finished = true;
                    }
                    _ => {}
                }
            }
            if finished {
                s.job = None;
                s.progress = 1.0;
            } else {
                return;
            }
        }
        // Lines appended after the scan started, once the filters placed them.
        if !self.stats_view_settled(true) {
            return;
        }
        let Some(s) = self.stats.as_ref() else {
            return;
        };
        let from = s.covered;
        let complete = self.stats_complete_lines();
        if from >= complete {
            return;
        }
        let to = complete.min(from + APPEND_BATCH);
        let filtered = self.is_filter_active();
        let parser = self.field_parser.clone();
        let window = self.level_window();
        let source = s.source.clone();
        let mut last_ts = s.last_ts;
        let mut part =
            crate::field_stats::FieldStats::new(s.result.slices).with_bare(s.result.bare);
        let mut scratch = crate::field_stats::Scratch::default();
        let mut reslice = false;
        for idx in from..to {
            let Some(line) = self.get_line(idx) else {
                continue;
            };
            // Timed like the scan does: its own timestamp, else the one above.
            let own = self.line_timestamp(idx).or_else(|| {
                crate::fields::line_timestamp(
                    parser.as_deref(),
                    &line,
                    crate::timestamp::FormatHint::default(),
                )
                .map(|(ms, _)| ms)
            });
            if let Some(ts) = own {
                last_ts = ts;
            }
            if filtered && self.filtered_lines.binary_search(&idx).is_err() {
                continue;
            }
            if !part.extend_slices(last_ts) {
                reslice = true;
                break;
            }
            source.with_value(parser.as_deref(), &line, &mut scratch, |v| {
                let level = if v.is_some() {
                    crate::fields::line_level(parser.as_deref(), &line, window) as u8
                } else {
                    0
                };
                part.add_line(v, level, last_ts);
            });
        }
        if let Some(s) = self.stats.as_mut() {
            if reslice {
                // A live log outgrew the slices: chosen again over the whole span.
                s.restart = true;
                return;
            }
            s.result.merge(part);
            s.covered = to;
            s.last_ts = last_ts;
            s.generation = s.generation.wrapping_add(1);
        }
    }

    /// Switches the search between text and regex (and the regex case toggle) and runs
    /// the query again.
    pub fn set_search_mode(&mut self, mode: SearchMode, case_sensitive: bool) {
        if mode == self.search_mode && case_sensitive == self.search_case_sensitive {
            return;
        }
        self.search_mode = mode;
        self.search_case_sensitive = case_sensitive;
        self.search_error = None;
        self.last_searched_query.clear();
        let query = self.search_query.clone();
        self.update_search(&query);
    }

    /// The compiled active search (`None` without one).
    pub fn search_matcher(&self) -> Option<&SearchMatcher> {
        (!self.last_searched_query.is_empty())
            .then_some(self.search_matcher.as_ref())
            .flatten()
    }

    /// The matcher of `query`: the active one when `query` is the active query.
    fn matcher_for(&self, query: &str) -> SearchMatcher {
        match &self.search_matcher {
            Some(m) if query == self.last_searched_query => m.clone(),
            _ => SearchMatcher::build(query, self.search_mode, self.search_case_sensitive)
                .unwrap_or_else(|_| SearchMatcher::Text(query.to_lowercase())),
        }
    }

    /// Drops a running search job, whose hits no longer apply. Returns whether it did.
    fn drop_search_job(&mut self) -> bool {
        if self
            .job
            .as_ref()
            .is_some_and(|j| j.kind == ScanKind::Search)
        {
            self.job = None;
            true
        } else {
            false
        }
    }

    /// Starts a background search over the visible lines for the active query. Byte-level
    /// hits (HEX view) are computed synchronously only while the HEX view is showing.
    fn start_search_job(&mut self) {
        let query = self.last_searched_query.clone();
        self.clear_search_hits();
        self.current_match_idx = None;
        // With context lines the search covers the rows shown, context rows included.
        let multiline = self.search_mode == SearchMode::Multiline;
        let filter = if self.has_context() {
            VisibleSet::Ranges(Arc::from(self.context_ranges.ranges()))
        } else if multiline && self.is_filter_active() {
            // The joined text skips exactly the lines the view hides (hidden lines and the
            // time window too, which a filter spec does not know).
            VisibleSet::Lines(Arc::from(self.filtered_lines.as_slice()))
        } else if self.filter.is_active() {
            VisibleSet::Filter(self.filter.clone())
        } else {
            VisibleSet::All
        };
        // The time window is applied to the hits as they are drained, so the worker must
        // not stop at the cap counting hits the window will drop; the drain caps and
        // counts instead. Otherwise the worker lists up to the cap and counts past it.
        // So must it under a search scope, applied in the drain too.
        self.resolve_scope_time();
        let limit = if ((self.is_time_filtered() || !self.hidden.is_empty()) && !self.has_context())
            || !self.search_scope.is_all()
        {
            usize::MAX
        } else {
            MAX_SEARCH_MATCHES
        };
        self.start_job(
            JobSpec::Search {
                matcher: self.matcher_for(&query),
                filter,
                limit,
                count_past_limit: true,
            },
            // A line scope starts the scan at its first line.
            self.scope_line_bounds().0,
        );
        if self.view_mode.is_bytes() {
            let (byte_matches, max_len) = self.find_byte_matches_from(&query, 0, MAX_BYTE_MATCHES);
            self.search_byte_matches = byte_matches;
            self.search_byte_max_len = max_len;
            self.current_match_idx = if self.search_byte_matches.is_empty() {
                None
            } else {
                Some(0)
            };
        } else {
            self.search_byte_matches = Vec::new();
            self.search_byte_max_len = 0;
        }
    }

    /// Spawns a job over `[start_line, end of file)` and makes it the running one.
    fn start_job(&mut self, spec: JobSpec, start_line: usize) {
        if self.auto_scan_running() && !matches!(spec, JobSpec::AutoBookmarks { .. }) {
            // Another scan takes over: the automatic bookmarks start again once it ends
            // (what was found so far stays, and is found again, appended lines too).
            self.auto_scan_pending = true;
            self.auto_appended.clear();
        }
        self.job_generation = self.job_generation.wrapping_add(1);
        let start_offset = if start_line == 0 {
            self.bom_len()
        } else {
            self.line_offsets
                .get(start_line)
                .copied()
                .unwrap_or(self.source.len())
        };
        let range = ScanRange {
            start_offset,
            end_offset: self.source.len(),
            start_line,
            encoding: self.encoding,
            ansi: self.ansi_effective(),
            parent_visible: self.parent_visible_before(start_line),
            level_window: self.level_window(),
            parser: self.field_parser.clone(),
        };
        // The file being tailed: for a pattern stream `path` is the pattern itself.
        let file = self.current_file.as_deref().unwrap_or(&self.path);
        self.job = Some(ScanJob::spawn(self.job_generation, file, range, spec));
    }

    /// Running background scan, if any: kind, progress in `0..=1`, hits so far.
    pub fn scan_progress(&self) -> Option<(ScanKind, f32, usize)> {
        self.job.as_ref().map(|j| (j.kind, j.progress, j.hits))
    }

    /// Applies the batches the running job sent since the last poll and finishes it.
    fn drain_job(&mut self) {
        let Some(mut job) = self.job.take() else {
            return;
        };
        let mut finished: Option<Result<usize, ()>> = None;
        while let Some(batch) = job.try_recv() {
            match batch {
                // Statistics and query jobs run in their own slots (`stats`, `query`).
                ScanBatch::Stats(_)
                | ScanBatch::Query(_)
                | ScanBatch::PatternTree(_)
                | ScanBatch::PatternCounts(_)
                | ScanBatch::Explain(_)
                | ScanBatch::Plot(_)
                | ScanBatch::Operations(_) => {}
                ScanBatch::MultiHits(found) => {
                    // The visible set was exact (hidden lines and time window included):
                    // only the search scope applies, on the first line of each hit.
                    let found: Vec<(usize, usize)> = if self.search_scope.is_all() {
                        found
                    } else {
                        found
                            .into_iter()
                            .filter(|&(first, _)| self.in_search_scope(first))
                            .collect()
                    };
                    job.hits += found.len();
                    if let Some(&(last, _)) = found.last() {
                        self.search_last_counted = last;
                        self.search_last_counted_exact = true;
                    }
                    self.search_total += found.len();
                    let room = MAX_SEARCH_MATCHES.saturating_sub(self.search_matches.len());
                    for &(first, end) in found.iter().take(room) {
                        self.search_matches.push(first);
                        self.search_ends.push(end);
                    }
                    self.search_generation = self.search_generation.wrapping_add(1);
                    if self.current_match_idx.is_none() && !self.search_matches.is_empty() {
                        self.current_match_idx = Some(0);
                    }
                }
                ScanBatch::Skipped(n) => self.search_skipped += n,
                ScanBatch::Lines(lines) if job.kind == ScanKind::AutoBookmarks => {
                    // Matched on the raw lines, whatever the filters and time window.
                    self.add_auto_bookmarks(lines);
                    job.hits = self.auto_bookmarks.len();
                }
                ScanBatch::Lines(mut lines) => {
                    // The job evaluates text and level only; the time window is applied
                    // here, by index, over the complete timestamp cache.
                    // A search over context ranges needs none: the ranges come from the
                    // matches, window applied, and context lines ignore the filters.
                    let ranged_search = job.kind == ScanKind::Search && self.has_context();
                    if self.is_time_filtered() && !ranged_search {
                        lines.retain(|&idx| self.in_time_range(idx));
                    }
                    // The hidden lines too: the job does not know them.
                    if !self.hidden.is_empty() && !ranged_search {
                        lines.retain(|&idx| !self.is_hidden(idx));
                    }
                    if job.kind == ScanKind::Search && !self.search_scope.is_all() {
                        lines.retain(|&idx| self.in_search_scope(idx));
                    }
                    job.hits += lines.len();
                    match job.kind {
                        ScanKind::FieldStats
                        | ScanKind::Query
                        | ScanKind::Patterns
                        | ScanKind::Explain
                        | ScanKind::Plot
                        | ScanKind::Operations => {}
                        ScanKind::Filter => {
                            self.extend_filtered(lines);
                            self.filter_generation = self.filter_generation.wrapping_add(1);
                        }
                        ScanKind::Search => {
                            // Hits past the cap are counted, not stored (a job under a
                            // time window sends them all, see `start_search_job`).
                            if let Some(&last) = lines.last() {
                                self.search_last_counted = last;
                                self.search_last_counted_exact = true;
                            }
                            self.search_total += lines.len();
                            let room = MAX_SEARCH_MATCHES.saturating_sub(self.search_matches.len());
                            self.search_matches.extend(lines.into_iter().take(room));
                            self.search_generation = self.search_generation.wrapping_add(1);
                            if self.current_match_idx.is_none()
                                && !self.view_mode.is_bytes()
                                && !self.search_matches.is_empty()
                            {
                                self.current_match_idx = Some(0);
                            }
                        }
                        ScanKind::Index
                        | ScanKind::Levels
                        | ScanKind::Timestamps
                        | ScanKind::AutoBookmarks
                        | ScanKind::Collapse => {}
                    }
                }
                ScanBatch::Groups(groups) => {
                    // Rows before the first line not scanned yet collapse as the groups
                    // arrive; the line at the top of the view stays there.
                    job.hits += groups.len();
                    let top = self.view_top_line;
                    let view = VisibleView {
                        filtered: self.is_filter_active(),
                        matches: &self.filtered_lines,
                        context: &self.context_ranges,
                        total: self.total_lines(),
                    };
                    self.collapse.push_final(groups, |pos| view.line_at(pos));
                    self.filter_generation = self.filter_generation.wrapping_add(1);
                    self.keep_top_line(top);
                }
                ScanBatch::CollapseCursor(detector) => {
                    let top = self.view_top_line;
                    self.apply_detection(detector, true);
                    self.keep_top_line(top);
                }
                ScanBatch::Counted { hits, last_line } => {
                    // Search hits past the cap: counted by the worker, never listed.
                    job.hits += hits;
                    self.search_total += hits;
                    self.search_last_counted = last_line;
                    self.search_last_counted_exact = true;
                }
                ScanBatch::Levels(levels) if job.kind == ScanKind::Timestamps => {
                    // Taken only where the cache stands, or it would misalign.
                    if self.timing_levels_next == Some(self.levels.len()) {
                        self.push_levels(&levels);
                        self.timing_levels_next = Some(self.levels.len());
                    } else {
                        self.timing_levels_next = None;
                    }
                }
                ScanBatch::Levels(levels) => {
                    self.push_levels(&levels);
                    job.hits = self.levels.len();
                }
                ScanBatch::Timestamps {
                    values,
                    parsed,
                    unordered,
                    hint,
                } => {
                    // What `fill_timestamps` does at the end of a pass.
                    let from = self.timestamps.len();
                    self.timestamps.extend_from_slice(&values);
                    self.note_out_of_order(from);
                    self.timestamps_parsed += parsed;
                    self.timestamps_unordered |= unordered;
                    self.timestamp_hint = hint;
                    self.feed_histogram();
                    job.hits = self.timestamps.len();
                }
                ScanBatch::Offsets {
                    offsets,
                    max_line_bytes,
                } => {
                    self.line_offsets.extend(offsets);
                    job.hits = self.line_offsets.len();
                    if max_line_bytes > self.max_line_bytes {
                        self.max_line_bytes = max_line_bytes;
                        let estimated_width = (max_line_bytes as f32) * 8.5 + 120.0;
                        self.max_detected_width = self.max_detected_width.max(estimated_width);
                    }
                }
                ScanBatch::Progress(p) => {
                    job.progress = if job.kind == ScanKind::Timestamps && job.range.end_offset > 0 {
                        // A resumed timing scan reports the share of the whole file.
                        let start = job.range.start_offset as f32;
                        let end = job.range.end_offset as f32;
                        (start + p * (end - start)) / end
                    } else {
                        p
                    };
                }
                ScanBatch::Done { lines } => {
                    finished = Some(Ok(lines));
                    break;
                }
                ScanBatch::Failed => {
                    finished = Some(Err(()));
                    break;
                }
            }
        }
        match finished {
            None => self.job = Some(job),
            Some(Err(())) => {
                drop(job);
                let file = self
                    .current_file
                    .clone()
                    .unwrap_or_else(|| self.path.clone());
                if let Ok(metadata) = std::fs::metadata(&file) {
                    let modified = metadata.modified().ok();
                    self.reload_from_start(metadata.len(), modified);
                }
            }
            Some(Ok(_)) => {
                let kind = job.kind;
                let end_offset = job.range.end_offset;
                drop(job);
                self.finish_job(kind, end_offset);
            }
        }
    }

    fn finish_job(&mut self, kind: ScanKind, end_offset: u64) {
        match kind {
            ScanKind::FieldStats
            | ScanKind::Query
            | ScanKind::Patterns
            | ScanKind::Explain
            | ScanKind::Plot
            | ScanKind::Operations => {}
            ScanKind::Index => {
                self.index_pending = false;
                self.index_ms = Some(self.index_started.elapsed().as_millis() as u64);
                self.buffer_generation = self.buffer_generation.wrapping_add(1);
                if self.source.len() > end_offset {
                    // The file grew while indexing: index the rest incrementally.
                    let last = self.line_offsets.len().saturating_sub(1);
                    if last > 0 {
                        self.rebuild_line_index_from(last);
                    } else {
                        self.rebuild_line_index_from(0);
                        return;
                    }
                }
                self.update_tail_fingerprint();
                if self.pending_window.is_some() {
                    // A window waits on the timing: time first, the filters would only
                    // run again once it applies.
                    self.request_timestamps();
                }
                if self.pending_filter {
                    self.pending_filter = false;
                    self.recompute_filtered_lines_from(0);
                } else if self.pending_search {
                    self.pending_search = false;
                    self.refresh_search_from(0);
                }
            }
            ScanKind::Filter => {
                if let Some(from) = self.pending_refresh_from.take() {
                    self.recompute_filtered_lines_from(from);
                }
                if self.pending_search {
                    self.pending_search = false;
                    self.refresh_search_from(0);
                } else if !self.last_searched_query.is_empty() {
                    self.refresh_search_from(0);
                }
            }
            ScanKind::Search => {
                if self.current_match_idx.is_none() && self.active_match_count() > 0 {
                    self.current_match_idx = Some(0);
                }
                if let Some(from) = self.pending_refresh_from.take() {
                    self.refresh_derived_state_from(from);
                }
            }
            ScanKind::Levels => {
                if let Some(from) = self.pending_refresh_from.take() {
                    self.refresh_derived_state_from(from);
                }
            }
            ScanKind::AutoBookmarks => self.finish_auto_scan(),
            ScanKind::Timestamps => {
                // Appends cancel the scan, so it normally ends with every line timed; if
                // not, the deferred work stays for the scan that finishes the job.
                if self.timestamps_complete() {
                    let pending_filter = std::mem::take(&mut self.pending_filter);
                    let pending_search = std::mem::take(&mut self.pending_search);
                    let pending_from = self.pending_refresh_from.take();
                    // A held window refreshes filters and search from scratch; otherwise
                    // run what was deferred while the scan ran.
                    if !self.on_timestamps_complete() {
                        if pending_filter {
                            self.recompute_filtered_lines_from(0);
                        } else if let Some(from) = pending_from {
                            self.recompute_filtered_lines_from(from);
                        }
                        if pending_search {
                            self.refresh_search_from(0);
                        } else if let Some(from) = pending_from {
                            self.refresh_search_from(from);
                        }
                    }
                }
            }
            ScanKind::Collapse => {
                // Lines appended while the scan ran are read now, from its end state.
                self.collapse_dirty = self.collapse_after_job.take();
                if let Some(from) = self.pending_refresh_from.take() {
                    self.refresh_derived_state_from(from);
                }
            }
        }
        // Groups waiting for the filter result, or for this scan to end.
        if self.job.is_none() {
            self.update_collapse();
        }
        // A timestamp scan queued behind this one, or displaced by it, resumes from the
        // first untimed line; then the levels, the lowest priority.
        if self.job.is_none() && self.timestamps_wanted {
            self.request_timestamps();
        }
        // An automatic-bookmark scan waiting for the index or displaced by another job;
        // then the levels, which it may itself displace.
        self.run_auto_scan_if_due();
        // Lines appended while a scan ran, or a level scan displaced by another job.
        self.ensure_levels();
    }

    /// Moves to the next hit and returns its target: a line index, or a byte offset in HEX view.
    pub fn search_next(&mut self, sound_enabled: bool) -> Option<usize> {
        let len = self.active_match_count();
        if len == 0 {
            return None;
        }
        let (mut next_idx, mut wrapped) = match self.current_match_idx {
            Some(curr) if curr + 1 < len => (curr + 1, false),
            Some(_) => (0, true),
            None => (0, false),
        };
        // The hits a collapsed group hides share its row: one step lands on the row,
        // the next moves past all of them.
        if let Some(curr) = self
            .current_match_idx
            .filter(|_| !wrapped && !self.view_mode.is_bytes() && self.collapse_rows())
        {
            next_idx = self.skip_hidden_hits_forward(next_idx, self.search_matches[curr]);
            if next_idx >= len {
                (next_idx, wrapped) = (0, true);
            }
        }
        Some(self.jump_to_match(next_idx, wrapped && sound_enabled))
    }

    /// Moves to the previous hit and returns its target: a line index, or a byte offset in HEX view.
    pub fn search_prev(&mut self, sound_enabled: bool) -> Option<usize> {
        let len = self.active_match_count();
        if len == 0 {
            return None;
        }
        let (mut prev_idx, mut wrapped) = match self.current_match_idx {
            Some(curr) if curr > 0 => (curr - 1, false),
            Some(_) => (len - 1, true),
            None => (len - 1, false),
        };
        if !self.view_mode.is_bytes() && self.collapse_rows() {
            let from = self
                .current_match_idx
                .filter(|_| !wrapped)
                .map(|i| self.search_matches[i]);
            match self.skip_hidden_hits_backward(prev_idx, from) {
                Some(idx) => prev_idx = idx,
                None => {
                    wrapped = true;
                    prev_idx = self
                        .skip_hidden_hits_backward(len - 1, None)
                        .unwrap_or(len - 1);
                }
            }
        }
        Some(self.jump_to_match(prev_idx, wrapped && sound_enabled))
    }

    /// Makes hit `idx` of the navigated list the current match (a click in the search
    /// results pane) and returns its target like `search_next`; `None` out of range. The
    /// exact line is shown: a collapsed group hiding it is expanded.
    pub fn select_match(&mut self, idx: usize) -> Option<usize> {
        if idx >= self.active_match_count() {
            return None;
        }
        if !self.view_mode.is_bytes() {
            self.reveal_line(self.search_matches[idx]);
        }
        Some(self.jump_to_match(idx, false))
    }

    fn jump_to_match(&mut self, idx: usize, beep: bool) -> usize {
        self.current_match_idx = Some(idx);
        let target = if self.view_mode.is_bytes() {
            let offset = self.search_byte_matches[idx].0;
            self.scroll_to_byte = Some(offset);
            offset
        } else {
            let line = self.search_matches[idx];
            self.scroll_to_line = Some(line);
            line
        };
        if beep {
            self.queue_sound(SoundAlertPreset::Beep);
        }
        target
    }

    // ----- Bookmarks -----

    /// CTRL + F2 on a row: removes its manual bookmark (and note), dismisses an automatic
    /// bookmark the row carries alone, else adds a manual bookmark.
    pub fn toggle_bookmark(&mut self, idx: usize) {
        if idx >= self.total_lines() {
            return;
        }
        if self.bookmarks.remove(&idx) {
            self.bookmark_notes.remove(&idx);
        } else if self.is_auto_bookmark(idx) {
            self.dismissed_auto.insert(idx);
            self.live_auto -= 1;
        } else {
            self.bookmarks.insert(idx);
        }
        self.bookmark_cursor = Some(idx);
        self.bookmark_changed();
    }

    /// Gives line `idx` a manual bookmark (an automatic one dismissed on it comes back);
    /// false when it has one already.
    pub fn add_bookmark(&mut self, idx: usize) -> bool {
        if idx >= self.total_lines() || self.bookmarks.contains(&idx) {
            return false;
        }
        self.bookmarks.insert(idx);
        if self.dismissed_auto.remove(&idx) && self.auto_bookmarks.contains(&idx) {
            self.live_auto += 1;
        }
        self.bookmark_cursor = Some(idx);
        self.bookmark_changed();
        true
    }

    /// "Remove bookmark" of the row context menu: what CTRL + F2 does on a bookmarked row.
    pub fn remove_bookmark(&mut self, idx: usize) {
        if self.is_bookmarked(idx) {
            self.toggle_bookmark(idx);
        }
    }

    /// Removes every manual bookmark with its note and dismisses every current automatic
    /// bookmark; lines appended later can still be bookmarked automatically.
    pub fn clear_bookmarks(&mut self) {
        if !self.bookmarks.is_empty() {
            self.bookmarks_dirty = true;
        }
        self.bookmarks.clear();
        self.bookmark_notes.clear();
        self.dismissed_auto
            .extend(self.auto_bookmarks.iter().copied());
        self.live_auto = 0;
        // Matches a running or owed scan still has to report for these lines arrive
        // dismissed too.
        self.auto_cleared_below = self.auto_cleared_below.max(self.total_lines());
        self.bookmark_cursor = None;
        self.bookmarks_generation = self.bookmarks_generation.wrapping_add(1);
    }

    /// Drops every bookmark, note, automatic bookmark and dismissal: the line indices no
    /// longer mean the same lines. The automatic ones are recomputed by the caller.
    fn reset_bookmarks(&mut self) {
        self.clear_bookmarks();
        // The refreshes an automatic-bookmark job deferred refer to the old index: they
        // are dropped with it, the rebuild refreshes everything.
        if self.auto_scan_running() {
            self.job = None;
        }
        self.auto_bookmarks.clear();
        self.dismissed_auto.clear();
        self.auto_appended.clear();
        self.live_auto = 0;
        self.auto_cleared_below = 0;
        self.auto_bookmarks_capped = false;
        self.auto_scan_pending = false;
        // An editor left open would write its note on whatever line now has its index.
        self.note_editor = None;
    }

    /// Marks a manual bookmark change for the overview strip and for persistence.
    fn bookmark_changed(&mut self) {
        self.bookmarks_dirty = true;
        self.bookmarks_generation = self.bookmarks_generation.wrapping_add(1);
    }

    /// Replaces the bookmarks (used when restoring them from the configuration).
    pub fn set_bookmarks<I: IntoIterator<Item = usize>>(&mut self, lines: I) {
        self.set_bookmarks_with_notes(lines, BTreeMap::new());
    }

    /// Replaces the bookmarks and their notes; a note of a line that is not among the
    /// bookmarks (or past the end of the stream) is dropped.
    pub fn set_bookmarks_with_notes<I: IntoIterator<Item = usize>>(
        &mut self,
        lines: I,
        notes: BTreeMap<usize, String>,
    ) {
        let total = self.total_lines();
        self.bookmarks = lines.into_iter().filter(|&l| l < total).collect();
        self.bookmark_notes = notes
            .into_iter()
            .filter(|(l, _)| self.bookmarks.contains(l))
            .map(|(l, text)| (l, normalize_note(&text)))
            .filter(|(_, text)| !text.is_empty())
            .collect();
        self.bookmark_cursor = None;
        self.bookmarks_dirty = false;
        self.bookmarks_generation = self.bookmarks_generation.wrapping_add(1);
    }

    /// Adds restored bookmarks and notes to the ones already there (a compressed stream
    /// restores them once extracted, and the user may have bookmarked rows meanwhile):
    /// a note the user wrote wins over the restored one.
    pub fn merge_bookmarks_with_notes<I: IntoIterator<Item = usize>>(
        &mut self,
        lines: I,
        notes: BTreeMap<usize, String>,
    ) {
        let total = self.total_lines();
        self.bookmarks
            .extend(lines.into_iter().filter(|&l| l < total));
        for (line, text) in notes {
            let text = normalize_note(&text);
            if self.bookmarks.contains(&line) && !text.is_empty() {
                self.bookmark_notes.entry(line).or_insert(text);
            }
        }
        self.bookmarks_generation = self.bookmarks_generation.wrapping_add(1);
    }

    /// The note of a manual bookmark, if it has one.
    pub fn bookmark_note(&self, idx: usize) -> Option<&str> {
        self.bookmark_notes.get(&idx).map(String::as_str)
    }

    /// Saves the note of line `idx` (see `normalize_note`). A note bookmarks the line
    /// (an automatic bookmark becomes a manual one, which is saved); an empty note
    /// removes the note and keeps the bookmark.
    pub fn set_bookmark_note(&mut self, idx: usize, text: &str) {
        if idx >= self.total_lines() {
            return;
        }
        let note = normalize_note(text);
        if note.is_empty() {
            if self.bookmark_notes.remove(&idx).is_none() {
                return;
            }
        } else {
            self.bookmarks.insert(idx);
            if self.dismissed_auto.remove(&idx) && self.auto_bookmarks.contains(&idx) {
                self.live_auto += 1;
            }
            self.bookmark_notes.insert(idx, note);
        }
        self.bookmark_changed();
    }

    /// Opens the stream bar's note editor on line `idx`, with its current note.
    pub fn open_note_editor(&mut self, idx: usize) {
        self.note_editor = Some(NoteEditor {
            line: idx,
            text: self.bookmark_note(idx).unwrap_or_default().to_string(),
            focus: true,
        });
    }

    /// Whether any row is bookmarked, manually or automatically.
    pub fn has_bookmarks(&self) -> bool {
        !self.bookmarks.is_empty() || self.live_auto > 0
    }

    /// Whether line `idx` carries a manual bookmark or an automatic one not dismissed.
    pub fn is_bookmarked(&self, idx: usize) -> bool {
        self.bookmarks.contains(&idx) || self.is_live_auto(idx)
    }

    /// Whether line `idx` carries only an automatic bookmark (drawn `☆`).
    pub fn is_auto_bookmark(&self, idx: usize) -> bool {
        !self.bookmarks.contains(&idx) && self.is_live_auto(idx)
    }

    fn is_live_auto(&self, idx: usize) -> bool {
        self.auto_bookmarks.contains(&idx) && !self.dismissed_auto.contains(&idx)
    }

    /// Automatic bookmarks found so far and the dismissed ones (the overview strip draws
    /// the difference).
    pub fn auto_bookmarks(&self) -> &BTreeSet<usize> {
        &self.auto_bookmarks
    }

    pub fn dismissed_auto_bookmarks(&self) -> &BTreeSet<usize> {
        &self.dismissed_auto
    }

    /// Whether matches were left out because the stream holds `auto_bookmark_max`
    /// automatic bookmarks.
    pub fn auto_bookmarks_capped(&self) -> bool {
        self.auto_bookmarks_capped
    }

    // ----- Selection highlight -----

    /// The token outlined in every row (a double-click), if any.
    pub fn selection_token(&self) -> Option<&str> {
        self.selection_token.as_deref()
    }

    /// A double-click (or the row menu) on `token`: it becomes the outlined token, or
    /// clears it when it is the outlined one already; `None` (empty space) clears it.
    pub fn toggle_selection_token(&mut self, token: Option<&str>) {
        self.selection_token = match token {
            Some(t) if self.selection_token.as_deref() != Some(t) => Some(t.to_string()),
            _ => None,
        };
    }

    /// `Esc` on the rows: clears the outlined token; `false` when there was none.
    pub fn clear_selection_token(&mut self) -> bool {
        self.selection_token.take().is_some()
    }

    // ----- Rule navigation (F4 / SHIFT + F4) -----

    /// The enabled rules whose pattern matches `line`, whatever their priority, as
    /// `(rule index, pattern)`: the entries of the row menu's "Next line of rule".
    pub fn rules_matching(&self, line: &str) -> Vec<(usize, String)> {
        self.compiled_highlights
            .iter()
            .enumerate()
            .filter(|(_, ch)| ch.enabled && !ch.pattern.is_empty() && ch.is_match(line))
            .map(|(i, ch)| (i, ch.pattern.clone()))
            .collect()
    }

    /// The rule `F4` walks to: the one picked in the row menu, if any.
    pub fn rule_cursor(&self) -> Option<usize> {
        self.rule_cursor
    }

    /// The pattern of the rule being sought while a walk goes on over several frames.
    pub fn rule_seek_pattern(&self) -> Option<&str> {
        let seek = self.rule_seek.as_ref()?;
        self.compiled_highlights
            .get(seek.rule)
            .map(|ch| ch.pattern.as_str())
    }

    /// Stops a walk still going on (`Esc`); `false` when there was none.
    pub fn cancel_rule_seek(&mut self) -> bool {
        self.rule_seek.take().is_some()
    }

    /// Starts a walk from line `from` (the selected row, else the top row) to the next
    /// (`forward`) or previous visible line matching the navigation rule; `rule` picks
    /// that rule first (the row menu). Without a navigation rule, the first enabled rule
    /// in priority order matching line `from` is used. Call `step_rule_seek` to walk.
    pub fn start_rule_seek(
        &mut self,
        rule: Option<usize>,
        forward: bool,
        from: usize,
    ) -> Result<(), RuleNavError> {
        if let Some(rule) = rule.filter(|r| *r < self.compiled_highlights.len()) {
            self.rule_cursor = Some(rule);
        }
        let rule = match self.rule_cursor {
            Some(rule) => rule,
            None => {
                let line = self.get_line(from).ok_or(RuleNavError::NoRuleOnRow)?;
                let first = self
                    .compiled_highlights
                    .iter()
                    .position(|ch| ch.enabled && !ch.pattern.is_empty() && ch.is_match(&line))
                    .ok_or(RuleNavError::NoRuleOnRow)?;
                self.rule_cursor = Some(first);
                first
            }
        };
        let len = self.visible_lines();
        if len == 0 {
            return Err(RuleNavError::Empty);
        }
        let view = self.rows_view();
        let (next, wrapped) = match (view.pos_of_line(from), forward) {
            (Some(pos), true) if pos + 1 < len => (pos + 1, false),
            (Some(_), true) => (0, true),
            (Some(0), false) => (len - 1, true),
            (Some(pos), false) => (pos - 1, false),
            // A start the filters hide: the first visible line after it, or before it.
            (None, true) => {
                let pos = view.pos_of_line_or_next(from);
                if pos < len {
                    (pos, false)
                } else {
                    (0, true)
                }
            }
            (None, false) => match view.pos_of_line_or_next(from).checked_sub(1) {
                Some(pos) => (pos.min(len - 1), false),
                None => (len - 1, true),
            },
        };
        // Every visible line once; a visible start line is tested last, after the wrap.
        let remaining = len;
        self.rule_seek = Some(RuleSeek {
            rule,
            forward,
            next,
            remaining,
            wrapped,
        });
        Ok(())
    }

    /// Walks the current rule seek for at most `budget`: on a match, the line is shown
    /// like a jump (`request_jump`: selected, centred, follow paused, a collapsed group
    /// hiding it expanded) and the seek ends. `None` when no seek is going on.
    pub fn step_rule_seek(
        &mut self,
        budget: std::time::Duration,
        lang: crate::i18n::Language,
    ) -> Option<RuleSeekStep> {
        let mut seek = self.rule_seek.take()?;
        let Some(rule) = self.compiled_highlights.get(seek.rule).cloned() else {
            return Some(RuleSeekStep::NotFound);
        };
        let started = std::time::Instant::now();
        let mut tested = 0usize;
        loop {
            let len = self.visible_lines();
            if seek.remaining == 0 || len == 0 {
                return Some(RuleSeekStep::NotFound);
            }
            if seek.next >= len {
                // The view shrank under the walk (a filter or a rotation): restart the
                // side it was walking from.
                if seek.forward {
                    seek.next = 0;
                    seek.wrapped = true;
                } else {
                    seek.next = len - 1;
                }
            }
            let line_idx = self.line_at(seek.next);
            let hit = line_idx
                .and_then(|idx| self.get_line(idx).map(|text| rule.is_match(&text)))
                .unwrap_or(false);
            if hit {
                let line = line_idx.unwrap_or(0);
                self.request_jump(line, lang);
                return Some(RuleSeekStep::Found {
                    line,
                    wrapped: seek.wrapped,
                });
            }
            seek.remaining -= 1;
            if seek.forward {
                if seek.next + 1 >= len {
                    seek.next = 0;
                    seek.wrapped = true;
                } else {
                    seek.next += 1;
                }
            } else if seek.next == 0 {
                seek.next = len - 1;
                seek.wrapped = true;
            } else {
                seek.next -= 1;
            }
            tested += 1;
            if tested.is_multiple_of(64) && started.elapsed() >= budget {
                self.rule_seek = Some(seek);
                return Some(RuleSeekStep::Pending);
            }
        }
    }

    /// The visible bookmark after (`forward`) or before line `from`, wrapping around, and
    /// whether it wrapped. For a front end with its own cursor: unlike `bookmark_next` /
    /// `bookmark_prev` it keeps no position of its own.
    pub fn bookmark_from(&self, from: usize, forward: bool) -> Option<(usize, bool)> {
        let visible = self.visible_bookmarks();
        let found = if forward {
            visible.iter().copied().find(|&l| l > from)
        } else {
            visible.iter().rev().copied().find(|&l| l < from)
        };
        match found {
            Some(line) => Some((line, false)),
            None if forward => visible.first().map(|&l| (l, true)),
            None => visible.last().map(|&l| (l, true)),
        }
    }

    /// The line after (`forward`) or before line `from` whose cached level passes
    /// `want` and that a row shows, wrapping around, and whether it wrapped. Lines whose
    /// level is not cached yet are not considered; nothing is read from the file.
    pub fn level_line_from(
        &self,
        from: usize,
        forward: bool,
        want: impl Fn(u8) -> bool,
    ) -> Option<(usize, bool)> {
        let n = self.levels.len();
        if n == 0 {
            return None;
        }
        let hit = |i: &usize| want(self.levels[*i]) && self.get_visible_row_of_line(*i).is_some();
        let found = if forward {
            (from.saturating_add(1)..n).find(hit)
        } else {
            (0..from.min(n)).rev().find(hit)
        };
        match found {
            Some(line) => Some((line, false)),
            None if forward => (0..=from.min(n - 1)).find(hit).map(|l| (l, true)),
            None => (from.min(n)..n).rev().find(hit).map(|l| (l, true)),
        }
    }

    /// Bookmarks, manual or automatic, that pass the active filters, in file order.
    fn visible_bookmarks(&self) -> Vec<usize> {
        let mut all: Vec<usize> = self
            .bookmarks
            .iter()
            .copied()
            .chain(
                self.auto_bookmarks
                    .iter()
                    .copied()
                    .filter(|l| !self.dismissed_auto.contains(l)),
            )
            .filter(|&l| self.is_line_visible(l))
            .collect();
        all.sort_unstable();
        all.dedup();
        all
    }

    // ----- Automatic bookmarks -----

    /// Enabled rules with "Bookmark matching lines" and a pattern.
    fn auto_rules(&self) -> Vec<CompiledHighlight> {
        self.compiled_highlights
            .iter()
            .filter(|c| c.bookmarks_lines())
            .cloned()
            .collect()
    }

    fn has_auto_rules(&self) -> bool {
        self.compiled_highlights.iter().any(|c| c.bookmarks_lines())
    }

    fn auto_rule_signature(&self) -> Vec<(String, bool, bool)> {
        self.compiled_highlights
            .iter()
            .filter(|c| c.bookmarks_lines())
            .map(|c| (c.pattern.clone(), c.regex.is_some(), c.case_sensitive))
            .collect()
    }

    /// Changes the `auto_bookmark_max` setting (clamped to its bounds) and recomputes the
    /// automatic bookmarks under the new cap. Dismissals stay.
    pub fn set_auto_bookmark_max(&mut self, max: usize) {
        let max = max.clamp(MIN_AUTO_BOOKMARK_MAX, MAX_AUTO_BOOKMARK_MAX);
        if max != self.auto_bookmark_max {
            self.auto_bookmark_max = max;
            self.recompute_auto_bookmarks();
        }
    }

    /// Matches every line of the stream against the flagged rules again: at once for a
    /// file up to the job threshold, on a worker thread above it (see
    /// `run_auto_scan_if_due`). Dismissals are the caller's business.
    fn recompute_auto_bookmarks(&mut self) {
        self.cancel_auto_job();
        self.restart_auto_bookmarks();
        self.run_auto_scan_if_due();
    }

    /// Forgets the automatic bookmarks found so far and owes a full scan when a rule asks
    /// for one; dismissals stay. The caller makes sure no stale job keeps reporting.
    fn restart_auto_bookmarks(&mut self) {
        if !self.auto_bookmarks.is_empty() || self.auto_bookmarks_capped {
            self.auto_bookmarks.clear();
            self.auto_bookmarks_capped = false;
            self.bookmarks_generation = self.bookmarks_generation.wrapping_add(1);
        }
        self.live_auto = 0;
        self.auto_appended.clear();
        self.auto_scan_pending = self.has_auto_rules();
    }

    fn auto_scan_running(&self) -> bool {
        self.job
            .as_ref()
            .is_some_and(|j| j.kind == ScanKind::AutoBookmarks)
    }

    /// Stops a running automatic-bookmark job, whose batches would be stale, and runs the
    /// refresh the appends deferred while it ran.
    fn cancel_auto_job(&mut self) {
        if self.auto_scan_running() {
            self.job = None;
            self.auto_appended.clear();
            self.after_auto_scan();
        }
    }

    /// `finish_job` of an automatic-bookmark scan: the matches of the lines appended
    /// meanwhile come after the job's, so the cap keeps the first ones in file order.
    fn finish_auto_scan(&mut self) {
        let appended = std::mem::take(&mut self.auto_appended);
        self.add_auto_bookmarks(appended);
        self.after_auto_scan();
    }

    /// What `finish_job` runs after an automatic-bookmark scan: the refreshes deferred
    /// while it held the job slot.
    fn after_auto_scan(&mut self) {
        if std::mem::take(&mut self.pending_filter) {
            self.recompute_filtered_lines_from(0);
        } else if let Some(from) = self.pending_refresh_from.take() {
            self.refresh_derived_state_from(from);
        }
        if std::mem::take(&mut self.pending_search) {
            self.refresh_search_from(0);
        }
    }

    /// Runs the owed full scan once it can: not while the index is being built or a
    /// compressed stream is still being extracted. Up to the job threshold it runs here;
    /// above it a worker covers the lines indexed now (preempting a level scan, waiting
    /// for any other), and later appends are matched as they arrive.
    pub(crate) fn run_auto_scan_if_due(&mut self) {
        if !self.auto_scan_pending || self.index_pending {
            return;
        }
        if self.compressed.as_ref().is_some_and(|c| !c.is_finalized()) {
            return;
        }
        let rules = self.auto_rules();
        if rules.is_empty() {
            self.auto_scan_pending = false;
            return;
        }
        let total = self.total_lines();
        if self.source.len() > self.job_threshold_bytes {
            if self
                .job
                .as_ref()
                .is_some_and(|j| j.kind != ScanKind::Levels)
            {
                return;
            }
            self.auto_scan_pending = false;
            self.auto_scan_end = total;
            // One match past the cap tells the engine that the cap left some out.
            let limit = self.auto_bookmark_max.saturating_add(1);
            self.start_job(JobSpec::AutoBookmarks { rules, limit }, 0);
            return;
        }
        self.auto_scan_pending = false;
        let found = self.match_auto_rules(&rules, 0, total);
        self.add_auto_bookmarks(found);
    }

    /// Lines of `[start, end)` matching any of `rules`, at most one past the room left
    /// under the cap.
    fn match_auto_rules(
        &self,
        rules: &[CompiledHighlight],
        start: usize,
        end: usize,
    ) -> Vec<usize> {
        let room = self
            .auto_bookmark_max
            .saturating_sub(self.auto_bookmarks.len())
            .saturating_add(1);
        self.match_auto_rules_up_to(rules, start, end, room)
    }

    /// Lines of `[start, end)` matching any of `rules`, at most `room`.
    fn match_auto_rules_up_to(
        &self,
        rules: &[CompiledHighlight],
        start: usize,
        end: usize,
        room: usize,
    ) -> Vec<usize> {
        let mut found = Vec::new();
        self.scan_lines(start, end, |idx, text| {
            if rules.iter().any(|r| r.is_match(text)) {
                found.push(idx);
            }
            found.len() < room
        });
        found
    }

    /// Adds automatic bookmarks in file order up to `auto_bookmark_max`; a match refused
    /// by the cap sets the capped flag.
    fn add_auto_bookmarks(&mut self, lines: Vec<usize>) {
        let mut changed = false;
        for line in lines {
            if self.auto_bookmarks.contains(&line) {
                continue;
            }
            if self.auto_bookmarks.len() >= self.auto_bookmark_max {
                self.auto_bookmarks_capped = true;
                break;
            }
            self.auto_bookmarks.insert(line);
            if line < self.auto_cleared_below {
                self.dismissed_auto.insert(line);
            }
            if !self.dismissed_auto.contains(&line) {
                self.live_auto += 1;
            }
            changed = true;
        }
        if changed {
            self.bookmarks_generation = self.bookmarks_generation.wrapping_add(1);
        }
    }

    /// Matches the lines appended from `start_idx` against the flagged rules, every one
    /// of them (no throttle). While a full scan is owed it covers them instead; while its
    /// job runs, only the lines past the job's range are matched here, so each line is
    /// matched once. A compressed stream still being extracted waits for the full scan.
    pub fn collect_auto_bookmarks(&mut self, start_idx: usize) {
        if !self.has_auto_rules() || self.auto_bookmarks_capped {
            return;
        }
        if self.compressed.as_ref().is_some_and(|c| !c.is_finalized()) {
            self.auto_scan_pending = true;
            return;
        }
        if self.auto_scan_pending {
            self.run_auto_scan_if_due();
            return;
        }
        let total = self.total_lines();
        let rules = self.auto_rules();
        if self.auto_scan_running() {
            // The job's last line may have been partial: it is matched here again. The
            // matches wait for the job's, which all come before them in the file.
            let start = start_idx.max(self.auto_scan_end.saturating_sub(1));
            let room = self
                .auto_bookmark_max
                .saturating_add(1)
                .saturating_sub(self.auto_appended.len());
            if start < total && room > 0 {
                let found = self.match_auto_rules_up_to(&rules, start, total, room);
                for line in found {
                    if !self.auto_appended.contains(&line) {
                        self.auto_appended.push(line);
                    }
                }
            }
            return;
        }
        if start_idx >= total {
            return;
        }
        let found = self.match_auto_rules(&rules, start_idx, total);
        self.add_auto_bookmarks(found);
    }

    /// Jumps to the next visible bookmark after the cursor (or after `from` when there is no
    /// cursor), wrapping around. Returns the target line.
    pub fn bookmark_next(&mut self, from: usize) -> Option<usize> {
        let visible = self.visible_bookmarks();
        if visible.is_empty() {
            return None;
        }
        let start = self.bookmark_cursor.unwrap_or(from);
        let target = match self.bookmark_cursor {
            Some(_) => visible.iter().copied().find(|&l| l > start),
            None => visible.iter().copied().find(|&l| l >= start),
        }
        .unwrap_or(visible[0]);
        self.bookmark_cursor = Some(target);
        self.scroll_to_line = Some(target);
        self.reveal_line(target);
        Some(target)
    }

    /// Tags of the note on bookmark `idx` (`#deploy` → `deploy`), in order, each once.
    pub fn bookmark_tags(&self, idx: usize) -> Vec<String> {
        self.bookmark_notes
            .get(&idx)
            .map(|note| crate::bookmark_report::parse_tags(note))
            .unwrap_or_default()
    }

    /// Every tag of the stream's notes with how many bookmarks carry it, by name.
    pub fn bookmark_tag_counts(&self) -> BTreeMap<String, usize> {
        let mut counts = BTreeMap::new();
        for note in self.bookmark_notes.values() {
            for tag in crate::bookmark_report::parse_tags(note) {
                *counts.entry(tag).or_default() += 1;
            }
        }
        counts
    }

    /// The next visible manual bookmark after line `from` whose note carries `tag`
    /// (normalized), wrapping around: `(line, wrapped)`. Only manual bookmarks have notes,
    /// hence tags. The view is not moved: the go-to popup jumps to it.
    pub fn bookmark_next_tagged(&self, from: usize, tag: &str) -> Option<(usize, bool)> {
        let tagged: Vec<usize> = self
            .bookmark_notes
            .iter()
            .filter(|(line, note)| {
                self.bookmarks.contains(line)
                    && crate::bookmark_report::parse_tags(note)
                        .iter()
                        .any(|t| t == tag)
            })
            .map(|(&line, _)| line)
            .filter(|&line| self.is_line_visible(line))
            .collect();
        match tagged.iter().copied().find(|&l| l > from) {
            Some(line) => Some((line, false)),
            None => tagged.first().map(|&line| (line, true)),
        }
    }

    /// How many bookmarks of this stream a report with `options` covers, without reading
    /// any line (what the report dialog shows while the options change).
    pub fn bookmark_report_count(&self, options: &crate::bookmark_report::ReportOptions) -> usize {
        let automatic: BTreeSet<usize> = if options.include_auto {
            self.auto_bookmarks
                .difference(&self.dismissed_auto)
                .copied()
                .collect()
        } else {
            BTreeSet::new()
        };
        crate::bookmark_report::select_bookmarks(
            &self.bookmarks,
            &automatic,
            &self.bookmark_notes,
            options,
        )
        .0
        .len()
    }

    /// The bookmarks of this stream as the report shows them: the manual ones with their
    /// notes and tags, the automatic ones (not dismissed) when included, a tag filter
    /// applied; timestamps as the view shows them.
    pub fn bookmark_report_stream(
        &self,
        title: String,
        options: &crate::bookmark_report::ReportOptions,
    ) -> crate::bookmark_report::ReportStream {
        use crate::bookmark_report::{select_bookmarks, ReportBookmark, ReportStream};
        let automatic: BTreeSet<usize> = self
            .auto_bookmarks
            .difference(&self.dismissed_auto)
            .copied()
            .collect();
        let (picked, auto_left_out) =
            select_bookmarks(&self.bookmarks, &automatic, &self.bookmark_notes, options);
        let bookmarks = picked
            .into_iter()
            .map(|(line, automatic)| {
                // The cache when the line is timed; else the line's own timestamp.
                let millis = self.line_timestamp(line).or_else(|| {
                    self.get_line(line).and_then(|text| {
                        crate::fields::line_timestamp(
                            self.field_parser.as_deref(),
                            &text,
                            self.timestamp_hint,
                        )
                        .map(|(millis, _)| millis)
                    })
                });
                ReportBookmark {
                    line,
                    millis,
                    time_text: millis
                        .map(|m| crate::timestamp::format_millis(self.to_display_clock(m))),
                    note: self.bookmark_notes.get(&line).cloned(),
                    tags: self.bookmark_tags(line),
                    automatic,
                }
            })
            .collect();
        let path = if self.is_stdin() {
            crate::stdin_source::STDIN_TITLE.to_string()
        } else if let Some(title) = self.source_title() {
            title
        } else {
            match &self.compressed {
                Some(c) => c.title(),
                None => self
                    .current_file
                    .as_deref()
                    .unwrap_or(&self.path)
                    .display()
                    .to_string(),
            }
        };
        ReportStream {
            title,
            path,
            total_lines: self.total_lines(),
            bookmarks,
            auto_left_out,
        }
    }

    /// Jumps to the previous visible bookmark before the cursor, wrapping around.
    pub fn bookmark_prev(&mut self, from: usize) -> Option<usize> {
        let visible = self.visible_bookmarks();
        if visible.is_empty() {
            return None;
        }
        let start = self.bookmark_cursor.unwrap_or(from);
        let target = match self.bookmark_cursor {
            Some(_) => visible.iter().rev().copied().find(|&l| l < start),
            None => visible.iter().rev().copied().find(|&l| l <= start),
        }
        .unwrap_or(*visible.last().unwrap());
        self.bookmark_cursor = Some(target);
        self.scroll_to_line = Some(target);
        self.reveal_line(target);
        Some(target)
    }

    // ----- Background-tab activity -----

    /// Counts lines appended while the stream is not displayed and records the most severe
    /// highlight among them (2 = rule with a sound alert, 1 = any rule, 0 = none).
    fn note_unseen(&mut self, start_idx: usize) {
        if self.displayed {
            return;
        }
        let total = self.total_lines();
        if start_idx >= total {
            return;
        }
        self.unseen_lines = self.unseen_lines.saturating_add(total - start_idx);
        // Bound the per-poll scan so a burst of writes cannot stall the UI thread.
        let scan_end = total.min(start_idx + 2_000);
        for idx in start_idx..scan_end {
            if self.unseen_severity >= 2 {
                break;
            }
            if let Some(line) = self.get_line(idx) {
                for ch in &self.compiled_highlights {
                    if !ch.enabled {
                        continue;
                    }
                    if ch.is_match(&line) {
                        let sev = if ch.sound_alert != SoundAlertPreset::None {
                            2
                        } else {
                            1
                        };
                        self.unseen_severity = self.unseen_severity.max(sev);
                        break;
                    }
                }
            }
        }
    }

    /// Called by the viewer when the stream is drawn: clears the unseen counter.
    pub fn mark_seen(&mut self) {
        self.displayed = true;
        self.unseen_lines = 0;
        self.unseen_severity = 0;
    }

    // ----- Go to line -----

    /// Resolves a go-to request. `input` is a 1-based line number, or `+N` / `-N` relative to
    /// `current_line` (0-based). Returns the resolved 0-based target and whether the requested
    /// line was hidden by the filters (in which case the first visible line at or after it,
    /// or the last visible line, is returned). `None` when the input is not a number.
    pub fn resolve_goto(&mut self, input: &str, current_line: usize) -> Option<GotoTarget> {
        let total = self.total_lines();
        if total == 0 {
            return None;
        }
        let s = input.trim();
        // A time rather than a line number: "14:02", "14:02:05" or a whole timestamp.
        // Checked first, because `14:02` is not a line number in any reading.
        // A new target replaces a time jump still waiting for the timing.
        self.cancel_goto_time();
        if s.contains(':') {
            // The cache is otherwise built only once a time window is set; a jump by time
            // on a fresh stream needs it as much. On a large stream it is built in the
            // background and the jump happens when it is complete.
            self.request_timestamps();
            if !self.timestamps_complete() {
                self.pending_goto_time = Some(s.to_owned());
                return Some(GotoTarget {
                    requested: 0,
                    line: 0,
                    hidden: false,
                    waiting: true,
                });
            }
            return self.resolve_goto_time(s);
        }
        let requested: usize = if let Some(rel) = s.strip_prefix('+') {
            current_line.saturating_add(rel.trim().parse::<usize>().ok()?)
        } else if let Some(rel) = s.strip_prefix('-') {
            current_line.saturating_sub(rel.trim().parse::<usize>().ok()?)
        } else {
            let number = s.parse::<usize>().ok()?.checked_sub(1)?;
            // A derived stream numbers its rows as the source does: the row holding that
            // source line, or the next one.
            match &self.derived {
                Some(d) => d.derived_line_at_or_after(number).unwrap_or(total - 1),
                None => number,
            }
        };
        let clamped = requested.min(total - 1);
        Some(self.goto_target_for(clamped, total))
    }

    /// A go-to-time input over the complete cache: the first line at or after that time.
    fn resolve_goto_time(&self, input: &str) -> Option<GotoTarget> {
        // Typed on the display clock, like the time range.
        let reference = self.to_display_clock(self.time_reference());
        let millis = self.from_display_clock(crate::timestamp::parse_user_time(input, reference)?);
        let line = self.goto_time(millis)?;
        Some(self.goto_target_for(line, self.total_lines()))
    }

    /// Where a jump to `line` actually lands: the line itself when it is visible, the next
    /// visible one when a filter hides it.
    pub fn goto_target_for(&self, line: usize, total: usize) -> GotoTarget {
        let clamped = line.min(total.saturating_sub(1));
        if !self.rows_filtered() {
            return GotoTarget {
                requested: clamped,
                line: clamped,
                hidden: false,
                waiting: false,
            };
        }
        let view = self.rows_view();
        let Some(last) = view.len().checked_sub(1).and_then(|p| view.line_at(p)) else {
            // Every line is filtered out: there is nowhere to jump, so stay put.
            return GotoTarget {
                requested: clamped,
                line: clamped,
                hidden: true,
                waiting: false,
            };
        };
        // A context line is a visible row like a match.
        let line = view
            .line_at(view.pos_of_line_or_next(clamped))
            .unwrap_or(last);
        GotoTarget {
            requested: clamped,
            line,
            hidden: line != clamped,
            waiting: false,
        }
    }

    /// Shows `line` from outside the stream (a result of a search across streams): the
    /// line itself, or the next visible one when the filters now hide it (as for Ctrl+G,
    /// with the same notice). Follow pauses, the row is selected, and the viewer centres
    /// it on its next frame. The stream's own search is left alone.
    pub fn request_jump(&mut self, line: usize, lang: crate::i18n::Language) -> GotoTarget {
        let target = self.goto_target_for(line, self.total_lines());
        self.follow_tail = false;
        self.reveal_line(target.line);
        self.pending_jump = Some(target.line);
        self.select_row(target.line);
        self.view_notice = target.hidden.then(|| {
            format!(
                "{} {} {}",
                target.requested + 1,
                crate::i18n::t(lang, "goto_hidden"),
                target.line + 1
            )
        });
        target
    }

    // ----- Lines hidden by hand -----

    /// Hides `lines` (the selected rows, or the cursor row) from the view, as a filter
    /// would: kept as ranges, so a run of a million lines is one entry.
    pub fn hide_lines(&mut self, lines: impl IntoIterator<Item = usize>) {
        let mut added: Vec<(usize, usize)> = Vec::new();
        for line in lines {
            match added.last_mut() {
                Some((_, end)) if line <= end.saturating_add(1) && line >= *end => *end = line,
                _ => added.push((line, line)),
            }
        }
        if added.is_empty() {
            return;
        }
        // Pruning in place needs the filtered lines to be the visible set already.
        let was_filtered = self.is_filter_active();
        let mut all = std::mem::take(&mut self.user_hidden);
        all.extend(added);
        self.user_hidden = merge_ranges(all);
        self.rebuild_hidden();
        self.hidden_changed(was_filtered);
    }

    /// Hides what a "Hide lines" command means: the selection when there is one and
    /// `row_line` (the row the command was given on, if any) is part of it, else the
    /// row of `row_line`, its whole group when it is a closed one. Returns the number of
    /// lines newly hidden.
    pub fn hide_selection_or_row(&mut self, row_line: Option<usize>) -> usize {
        let before = self.hidden_count();
        let selection_applies = self.has_selection()
            && row_line.is_none_or(|l| self.selection_all || self.selection.contains(&l));
        if selection_applies {
            if self.selection_all {
                let rows = self.visible_line_count();
                let lines: Vec<usize> = (0..rows)
                    .filter_map(|r| self.row_span(r))
                    .flat_map(|(a, b)| a..=b)
                    .collect();
                self.hide_lines(lines);
            } else {
                let lines: Vec<usize> = self.selection.iter().copied().collect();
                self.hide_lines(lines);
            }
        } else if let Some(line) = row_line {
            let lines = self.row_selection(line);
            self.hide_lines(lines);
        }
        self.hidden_count().saturating_sub(before)
    }

    /// Shows the hidden range at `index` of `hidden_ranges` again.
    pub fn show_hidden_range(&mut self, index: usize) {
        if index < self.user_hidden.len() {
            self.user_hidden.remove(index);
            self.rebuild_hidden();
            self.hidden_changed(false);
        }
    }

    pub fn show_all_hidden(&mut self) {
        if !self.user_hidden.is_empty() {
            self.user_hidden.clear();
            self.rebuild_hidden();
            self.hidden_changed(false);
        }
    }

    /// The ranges hidden by hand, inclusive, in line order.
    pub fn hidden_ranges(&self) -> &[(usize, usize)] {
        &self.user_hidden
    }

    /// `hidden`: the ranges hidden by hand, with the record tails in the column view.
    fn rebuild_hidden(&mut self) {
        if self.record_tails.is_empty() || !self.columns_shown() {
            self.hidden = self.user_hidden.clone();
            return;
        }
        let mut all = self.user_hidden.clone();
        all.extend_from_slice(&self.record_tails);
        all.sort_unstable();
        let mut out: Vec<(usize, usize)> = Vec::with_capacity(all.len());
        for (a, b) in all {
            match out.last_mut() {
                Some((_, end)) if a <= end.saturating_add(1) => *end = (*end).max(b),
                _ => out.push((a, b)),
            }
        }
        self.hidden = out;
    }

    /// Lines read per call by `scan_records`.
    const RECORD_SCAN_BUDGET: usize = 50_000;

    /// Finds the CSV records whose quoted cell runs over several lines (a CSV parser
    /// only), a bounded pass per call from where the last one stopped; the lines after a
    /// record's first leave the column view, which draws them in that row.
    fn scan_records(&mut self) {
        let delimited = matches!(
            self.field_parser.as_deref(),
            Some(FieldParser::Delimited(_))
        );
        if !delimited {
            if !self.record_tails.is_empty() || self.record_scan_next > 0 {
                self.record_tails.clear();
                self.record_scan_next = 0;
                self.record_open = None;
                self.rebuild_hidden();
                self.hidden_changed(false);
            }
            return;
        }
        let total = self.total_lines();
        if self.index_pending || self.record_scan_next >= total {
            return;
        }
        let from = self.record_scan_next;
        let to = (from + Self::RECORD_SCAN_BUDGET).min(total);
        let mut open = self.record_open;
        let mut fresh: Vec<(usize, usize)> = Vec::new();
        self.scan_lines(from, to, |idx, text| {
            match open {
                Some(head) => {
                    match fresh.last_mut() {
                        Some((_, end)) if *end + 1 == idx => *end = idx,
                        _ => fresh.push((idx, idx)),
                    }
                    if crate::fields::toggles_quote(text)
                        || idx - head + 1 >= crate::fields::MAX_RECORD_LINES
                    {
                        open = None;
                    }
                }
                None if crate::fields::toggles_quote(text) => open = Some(idx),
                None => {}
            }
            true
        });
        self.record_scan_next = to;
        self.record_open = open;
        if fresh.is_empty() {
            return;
        }
        for range in fresh {
            match self.record_tails.last_mut() {
                Some((_, end)) if *end + 1 == range.0 => *end = range.1,
                _ => self.record_tails.push(range),
            }
        }
        // The rows drawn before were the record's first lines alone.
        self.field_rows.clear();
        if self.columns_shown() {
            let was_filtered = self.is_filter_active();
            self.rebuild_hidden();
            self.hidden_changed(was_filtered);
        }
    }

    /// `text`, the line `idx`, with the lines that continue its quoted CSV record (the
    /// record's whole text, with its line breaks), or `text` itself.
    fn record_text<'a>(&self, idx: usize, text: &'a str) -> std::borrow::Cow<'a, str> {
        let i = self.record_tails.partition_point(|&(a, _)| a <= idx);
        let tail = self
            .record_tails
            .get(i)
            .filter(|&&(a, _)| a == idx + 1)
            .copied();
        let Some((_, end)) = tail else {
            return std::borrow::Cow::Borrowed(text);
        };
        let mut out = text.trim_end_matches(['\r', '\n']).to_string();
        for l in idx + 1..=end {
            out.push('\n');
            if let Some(next) = self.get_line(l) {
                out.push_str(next.trim_end_matches(['\r', '\n']));
            }
        }
        std::borrow::Cow::Owned(out)
    }

    /// Restores saved ranges (`hidden=`). They are all kept, even past the current end:
    /// a stream still being indexed, decompressed or derived has not reached them yet,
    /// and the count only covers the lines that exist.
    pub fn set_hidden_ranges(&mut self, ranges: Vec<(usize, usize)>) {
        let ranges: Vec<_> = ranges.into_iter().filter(|&(a, b)| a <= b).collect();
        let ranges = merge_ranges(ranges);
        if ranges != self.user_hidden {
            self.user_hidden = ranges;
            self.rebuild_hidden();
            self.recompute_filtered_lines();
        }
    }

    /// How many existing lines are hidden (a saved range may reach past the end).
    pub fn hidden_count(&self) -> usize {
        let total = self.total_lines();
        self.user_hidden
            .iter()
            .filter(|&&(a, _)| a < total)
            .map(|&(a, b)| b.min(total - 1) - a + 1)
            .fold(0usize, usize::saturating_add)
    }

    pub fn is_hidden(&self, idx: usize) -> bool {
        let i = self.hidden.partition_point(|&(_, end)| end < idx);
        self.hidden.get(i).is_some_and(|&(start, _)| start <= idx)
    }

    /// The hidden ranges changed. `prune`: lines were only hidden, none shown again, and
    /// the filtered lines were already the visible set, so they can be pruned in place.
    fn hidden_changed(&mut self, prune: bool) {
        self.hidden_dirty = true;
        // A hidden row cannot stay selected.
        let hidden = std::mem::take(&mut self.hidden);
        let is_hidden = |l: usize| {
            let i = hidden.partition_point(|&(_, end)| end < l);
            hidden.get(i).is_some_and(|&(start, _)| start <= l)
        };
        self.selection.retain(|&l| !is_hidden(l));
        self.selection_all = false;
        if self.selection_anchor.is_some_and(is_hidden) {
            self.selection_anchor = None;
        }
        if self
            .char_selection
            .as_ref()
            .is_some_and(|c| is_hidden(c.line))
        {
            self.char_selection = None;
        }
        self.hidden = hidden;
        // Hiding only takes lines out: a complete filter result is pruned in place
        // (no rescan, the view keeps its place); anything else filters again.
        let complete = self.is_filter_active()
            && !self.index_pending
            && !self.pending_filter
            && self.pending_refresh_from.is_none()
            && self.job.as_ref().is_none_or(|j| j.kind != ScanKind::Filter)
            && self.context.is_none()
            && !self.filtered_lines.is_empty();
        if prune && complete {
            let top = self.view_top_line;
            let hidden = std::mem::take(&mut self.hidden);
            self.filtered_lines.retain(|&l| {
                let i = hidden.partition_point(|&(_, end)| end < l);
                hidden.get(i).is_none_or(|&(start, _)| start > l)
            });
            self.hidden = hidden;
            self.context_ranges = self.context_ranges_for(&self.filtered_lines);
            self.filter_generation = self.filter_generation.wrapping_add(1);
            self.mark_collapse_dirty(0);
            self.refresh_search_from(0);
            self.update_collapse();
            self.keep_top_line(top);
        } else {
            self.recompute_filtered_lines();
        }
    }

    /// Opens the view at `line` (1-based, `fasttail app.log:1204`): selected and centred,
    /// follow paused, as go to line does. While the index is still being built and has
    /// not reached the line, the landing waits for it (see `poll_updates`); a line past
    /// the end lands on the last line with a notice.
    pub fn open_at_line(&mut self, line: usize, lang: crate::i18n::Language) {
        self.follow_tail = false;
        self.pending_open_line = Some((line.saturating_sub(1), lang));
        self.land_open_line();
    }

    /// Whether a line from the command line still waits for the index.
    pub fn open_line_pending(&self) -> bool {
        self.pending_open_line.is_some()
    }

    fn land_open_line(&mut self) {
        let Some((line, lang)) = self.pending_open_line else {
            return;
        };
        let total = self.total_lines();
        if line >= total && self.index_pending {
            return;
        }
        self.pending_open_line = None;
        if total == 0 {
            return;
        }
        self.request_jump(line, lang);
        if line >= total {
            self.view_notice = Some(
                crate::i18n::t(lang, "line_past_end")
                    .replace("{line}", &(line + 1).to_string())
                    .replace("{total}", &total.to_string()),
            );
        }
    }

    // ----- Row selection, clipboard text and export -----

    /// Selects only the row of `idx` and makes it the anchor for Shift+click ranges. The
    /// row of a collapsed group selects every line of the group.
    pub fn select_row(&mut self, idx: usize) {
        self.selection.clear();
        self.selection_all = false;
        self.selection.extend(self.row_selection(idx));
        self.selection_anchor = Some(idx);
    }

    /// Adds or removes the row of `idx` (Ctrl+click) and makes it the anchor.
    pub fn toggle_row(&mut self, idx: usize) {
        if self.selection_all {
            // Materialise "all visible" before removing one row from it.
            self.selection = (0..self.visible_lines())
                .filter_map(|p| self.line_at(p))
                .collect();
            self.selection_all = false;
        }
        let lines = self.row_selection(idx);
        if self.selection.contains(&idx) {
            for line in lines {
                self.selection.remove(&line);
            }
        } else {
            self.selection.extend(lines);
        }
        self.selection_anchor = Some(idx);
    }

    /// Selects the visible rows between the anchor and `idx` (Shift+click); hidden rows
    /// in between stay unselected. Without a usable anchor this selects `idx` alone.
    pub fn extend_selection_to(&mut self, idx: usize) {
        let anchor_row = self
            .selection_anchor
            .and_then(|a| self.get_visible_row_of_line(a));
        let target_row = self.get_visible_row_of_line(idx);
        match (anchor_row, target_row) {
            (Some(a), Some(b)) => {
                let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                self.selection_all = false;
                for row in lo..=hi {
                    if let Some(line) = self.get_actual_line_idx(row) {
                        let lines = self.row_selection(line);
                        self.selection.extend(lines);
                    }
                }
            }
            _ => self.select_row(idx),
        }
    }

    /// Selects every row visible under the active filters (Ctrl+A), lazily.
    pub fn select_all_visible(&mut self) {
        self.char_selection = None;
        self.selection.clear();
        self.selection_all = true;
        self.selection_anchor = None;
    }

    pub fn clear_selection(&mut self) {
        self.selection.clear();
        self.selection_all = false;
        self.selection_anchor = None;
    }

    pub fn has_selection(&self) -> bool {
        self.selection_all || !self.selection.is_empty()
    }

    pub fn is_selected(&self, idx: usize) -> bool {
        if self.selection_all {
            self.is_line_visible(idx)
        } else {
            self.selection.contains(&idx)
        }
    }

    /// First and last selected line, without listing the selection (cheap with CTRL + A
    /// on a huge file); `None` without a selection.
    pub fn selection_bounds(&self) -> Option<(usize, usize)> {
        if self.selection_all {
            let n = self.visible_lines();
            (n > 0)
                .then(|| self.line_at(0).zip(self.line_at(n - 1)))
                .flatten()
        } else {
            self.selection
                .first()
                .copied()
                .zip(self.selection.last().copied())
        }
    }

    /// The first `max` selected lines and whether there were more, without listing the
    /// rest of a CTRL + A selection.
    pub fn selected_lines_capped(&self, max: usize) -> (Vec<usize>, bool) {
        let mut lines: Vec<usize> = if self.selection_all {
            (0..self.visible_lines())
                .filter_map(|p| self.line_at(p))
                .take(max + 1)
                .collect()
        } else {
            self.selection.iter().copied().take(max + 1).collect()
        };
        let capped = lines.len() > max;
        lines.truncate(max);
        (lines, capped)
    }

    /// Selected line indices in file order (with CTRL + A, every visible line, those a
    /// collapsed group hides included).
    pub fn selected_lines(&self) -> Vec<usize> {
        if self.selection_all {
            (0..self.visible_lines())
                .filter_map(|p| self.line_at(p))
                .collect()
        } else {
            self.selection.iter().copied().collect()
        }
    }

    /// Plain text for the clipboard: the selected rows, or the current search hit when
    /// nothing is selected. One line per row, no line numbers or markers.
    pub fn copy_selection_text(&self) -> Option<String> {
        let lines = if self.has_selection() {
            self.selected_lines()
        } else {
            self.current_search_line().into_iter().collect()
        };
        if lines.is_empty() {
            return None;
        }
        let mut out = String::new();
        for (n, idx) in lines.iter().enumerate() {
            if n > 0 {
                out.push('\n');
            }
            if let Some(line) = self.get_line(*idx) {
                out.push_str(&line);
            }
        }
        Some(out)
    }

    /// Writes the given rows as text lines to `sink`, streaming; returns the row count.
    pub fn export_lines<I, W>(&self, indices: I, sink: &mut W) -> std::io::Result<usize>
    where
        I: IntoIterator<Item = usize>,
        W: Write,
    {
        let mut count = 0;
        for idx in indices {
            if let Some(line) = self.get_line(idx) {
                sink.write_all(line.as_bytes())?;
                sink.write_all(b"\n")?;
                count += 1;
            }
        }
        sink.flush()?;
        Ok(count)
    }

    /// Exports the lines that pass the active filters (all lines without filters), those
    /// a collapsed group hides included: the collapse never changes what is exported.
    pub fn export_visible<W: Write>(&self, sink: &mut W) -> std::io::Result<usize> {
        let lines = (0..self.visible_lines()).filter_map(|p| self.line_at(p));
        self.export_lines(lines, sink)
    }

    /// Exports the lines matching the current search query.
    pub fn export_search_matches<W: Write>(&self, sink: &mut W) -> std::io::Result<usize> {
        self.export_lines(self.search_matches.iter().copied(), sink)
    }

    pub fn current_search_line(&self) -> Option<usize> {
        self.current_match_idx
            .and_then(|idx| self.search_matches.get(idx).copied())
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn claim_span_fast_path_matches_the_subtraction() {
        use super::{claim_span, HighlightSpan, SpanStyle};
        // The subtraction alone, as `claim_span` computed it before the fast path.
        fn reference(spans: &mut Vec<HighlightSpan>, start: usize, end: usize, style: SpanStyle) {
            let mut pieces = vec![(start, end)];
            for sp in spans.clone() {
                let mut next = Vec::new();
                for (s, e) in pieces {
                    if e <= sp.start || s >= sp.end {
                        next.push((s, e));
                    } else {
                        if s < sp.start {
                            next.push((s, sp.start));
                        }
                        if e > sp.end {
                            next.push((sp.end, e));
                        }
                    }
                }
                pieces = next;
            }
            for (s, e) in pieces {
                if s < e {
                    spans.push(HighlightSpan {
                        start: s,
                        end: e,
                        style,
                    });
                }
            }
        }
        let style = SpanStyle::Label(0);
        let claims = [
            (10, 20),
            (30, 40),
            (0, 5),
            (15, 35),
            (5, 10),
            (40, 40),
            (38, 50),
            (0, 60),
        ];
        let (mut fast, mut slow) = (Vec::new(), Vec::new());
        for (s, e) in claims {
            claim_span(&mut fast, s, e, style);
            reference(&mut slow, s, e, style);
            assert_eq!(fast, slow, "after claiming {s}..{e}");
        }
    }
    use super::{contains_case_insensitive, counted_hits_from, find_case_insensitive};

    #[test]
    fn counted_hits_replaced_by_a_rescan() {
        // Not capped: the listed hits at or after `start`.
        assert_eq!(counted_hits_from(10, 3, 5, 5, 40, true), Some(2));
        // Capped with a listed hit past `start`: every counted-only hit follows it.
        assert_eq!(counted_hits_from(10, 3, 5, 9, 90, true), Some(6));
        // Capped, every listed hit before `start`: known only at the edges.
        assert_eq!(counted_hits_from(100, 5, 5, 9, 90, true), Some(0));
        assert_eq!(counted_hits_from(100, 5, 5, 9, 99, false), Some(0));
        assert_eq!(counted_hits_from(90, 5, 5, 9, 90, true), Some(1));
        assert_eq!(counted_hits_from(90, 5, 5, 9, 90, false), None);
        assert_eq!(counted_hits_from(80, 5, 5, 9, 90, true), None);
    }

    #[test]
    fn ascii_needle_matches_inside_utf8_haystack_on_char_boundaries() {
        // The fast path scans bytes: UTF-8 continuation bytes are >= 0x80, so an ASCII
        // needle can only ever match at a character boundary. Slicing must not panic.
        let haystack = "città: ERROR débordement Error";
        let hits = find_case_insensitive(haystack, "error");
        assert_eq!(hits.len(), 2);
        for (s, e) in hits {
            assert_eq!(haystack[s..e].to_lowercase(), "error");
        }
        assert!(contains_case_insensitive(haystack, "error"));
        assert!(!contains_case_insensitive(haystack, "warn"));
    }

    #[test]
    fn non_ascii_needle_still_uses_the_lowercasing_path() {
        let haystack = "ERRORE CITTÀ";
        let hits = find_case_insensitive(haystack, "città");
        assert_eq!(hits.len(), 1);
        let (s, e) = hits[0];
        assert_eq!(&haystack[s..e], "CITTÀ");
        assert!(contains_case_insensitive(haystack, "città"));
    }

    #[test]
    fn matches_are_non_overlapping_and_case_folded() {
        let haystack = "aaAAaa";
        assert_eq!(
            find_case_insensitive(haystack, "aa"),
            vec![(0, 2), (2, 4), (4, 6)]
        );
        assert!(find_case_insensitive(haystack, "").is_empty());
        assert!(contains_case_insensitive(haystack, ""));
    }

    #[test]
    fn test_claim_span_deduction_and_overflow() {
        use super::{claim_span, HighlightSpan, HighlightStyle, SpanStyle};
        use crate::color::Rgba;

        let style_a = SpanStyle::Rule(HighlightStyle {
            fg: Rgba::RED,
            bg: Rgba::BLACK,
            bold: false,
            italic: false,
        });
        let style_b = SpanStyle::Label(1);

        let mut spans = Vec::new();
        // Claim first span [10, 50)
        assert!(!claim_span(&mut spans, 10, 50, style_a));
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].start, 10);
        assert_eq!(spans[0].end, 50);

        // Claim non-overlapping span [60, 80)
        assert!(!claim_span(&mut spans, 60, 80, style_b));
        assert_eq!(spans.len(), 2);

        // Claim overlapping span [0, 100) which should subtract [10, 50) and [60, 80)
        // leaving pieces [0, 10), [50, 60), [80, 100)
        assert!(!claim_span(&mut spans, 0, 100, style_b));
        assert_eq!(spans.len(), 5);
        assert_eq!(spans[2].start, 0);
        assert_eq!(spans[2].end, 10);
        assert_eq!(spans[3].start, 50);
        assert_eq!(spans[3].end, 60);
        assert_eq!(spans[4].start, 80);
        assert_eq!(spans[4].end, 100);

        // Test overflow path with many pieces
        let mut many_spans = Vec::new();
        for i in 0..10 {
            many_spans.push(HighlightSpan {
                start: i * 20 + 5,
                end: i * 20 + 15,
                style: style_a,
            });
        }
        // [0, 200) subtracted by 10 existing spans will create 11 pieces, more than the 8 kept on the stack
        assert!(!claim_span(&mut many_spans, 0, 200, style_b));
        assert_eq!(many_spans.len(), 21);
    }

    #[test]
    fn view_column_switches_belong_to_the_stream() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cols.log");
        std::fs::write(&path, "one\ntwo\n").unwrap();
        let mut a = super::TailEngine::open(&path).unwrap();
        let b = super::TailEngine::open(&path).unwrap();
        assert!(a.show_line_numbers && !a.show_time_delta);
        assert!(!a.view_columns_dirty);

        // Setting the current value is not a change to save.
        a.set_show_line_numbers(true);
        a.set_show_time_delta(false);
        assert!(!a.view_columns_dirty);

        a.set_show_line_numbers(false);
        a.set_show_time_delta(true);
        assert!(a.view_columns_dirty);
        assert!(!a.show_line_numbers && a.show_time_delta);
        assert!(b.show_line_numbers && !b.show_time_delta && !b.view_columns_dirty);
    }

    mod bookmarks {
        use super::super::{
            normalize_note, HighlightRule, TailEngine, DEFAULT_AUTO_BOOKMARK_MAX, MAX_NOTE_CHARS,
        };
        use std::collections::BTreeSet;
        use std::io::Write;
        use std::time::{Duration, Instant};

        /// A log whose line `i` reads `line i` and, on every `every`-th line, `OOM`.
        fn log_with_oom(dir: &std::path::Path, lines: usize, every: usize) -> std::path::PathBuf {
            let path = dir.join("app.log");
            let mut text = String::new();
            for i in 0..lines {
                if i % every == 0 {
                    text.push_str(&format!("line {i} OutOfMemoryError\n"));
                } else {
                    text.push_str(&format!("line {i} fine\n"));
                }
            }
            std::fs::write(&path, text).unwrap();
            path
        }

        fn bookmarking(pattern: &str) -> HighlightRule {
            let mut rule = HighlightRule::new(pattern, [255, 255, 255], [0, 0, 0], false);
            rule.auto_bookmark = true;
            rule
        }

        fn auto(engine: &TailEngine) -> Vec<usize> {
            engine.auto_bookmarks().iter().copied().collect()
        }

        fn settle(engine: &mut TailEngine) {
            let start = Instant::now();
            loop {
                engine.poll_updates();
                if engine.scan_progress().is_none() && !engine.index_pending {
                    return;
                }
                assert!(start.elapsed() < Duration::from_secs(30), "scan hangs");
                std::thread::sleep(Duration::from_millis(2));
            }
        }

        fn append(path: &std::path::Path, text: &str) {
            std::fs::OpenOptions::new()
                .append(true)
                .open(path)
                .unwrap()
                .write_all(text.as_bytes())
                .unwrap();
        }

        #[test]
        fn notes_are_one_trimmed_line_of_at_most_200_characters() {
            assert_eq!(
                normalize_note("  retry\tstorm\r\nstarts  "),
                "retry storm  starts"
            );
            let long: String = "é".repeat(350);
            let kept = normalize_note(&long);
            assert_eq!(kept.chars().count(), MAX_NOTE_CHARS);
            assert_eq!(normalize_note(" \n\t "), "");
        }

        #[test]
        fn a_note_bookmarks_the_row_and_an_empty_note_keeps_the_bookmark() {
            let dir = tempfile::tempdir().unwrap();
            let path = log_with_oom(dir.path(), 10, 100);
            let mut engine = TailEngine::open(&path).unwrap();
            engine.set_bookmark_note(4, "first OOM");
            assert!(engine.bookmarks.contains(&4) && engine.bookmarks_dirty);
            assert_eq!(engine.bookmark_note(4), Some("first OOM"));
            engine.bookmarks_dirty = false;
            engine.set_bookmark_note(4, "   ");
            assert!(engine.bookmarks.contains(&4) && engine.bookmark_note(4).is_none());
            assert!(engine.bookmarks_dirty);
            engine.set_bookmark_note(4, "again");
            engine.toggle_bookmark(4);
            assert!(!engine.is_bookmarked(4) && engine.bookmark_notes.is_empty());
            // An empty note on a row without a bookmark changes nothing.
            engine.set_bookmark_note(5, "");
            assert!(!engine.is_bookmarked(5));
        }

        #[test]
        fn a_rule_bookmarks_existing_and_appended_lines_even_under_a_higher_rule() {
            let dir = tempfile::tempdir().unwrap();
            let path = log_with_oom(dir.path(), 30, 10);
            let mut engine = TailEngine::open(&path).unwrap();
            engine.size_check_interval = Duration::ZERO;
            // The first rule paints every OOM line; the second bookmarks them.
            engine.set_highlight_rules(vec![
                HighlightRule::new("line", [255, 0, 0], [0, 0, 0], false),
                bookmarking("outofmemory"),
            ]);
            assert_eq!(auto(&engine), vec![0, 10, 20]);
            assert!(engine.is_auto_bookmark(10) && engine.is_bookmarked(10));
            assert!(engine.bookmarks.is_empty(), "never manual");
            append(&path, "late OutOfMemoryError\nquiet\nOutOfMemory");
            engine.poll_updates();
            // The unterminated last line counts once it matches, and again only once.
            append(&path, "Error again\n");
            engine.poll_updates();
            assert_eq!(auto(&engine), vec![0, 10, 20, 30, 32]);
            assert_eq!(engine.bookmark_next(0), Some(0));
            assert_eq!(engine.bookmark_next(0), Some(10));
        }

        #[test]
        fn dismissal_and_notes_on_automatic_rows() {
            let dir = tempfile::tempdir().unwrap();
            let path = log_with_oom(dir.path(), 50, 10);
            let mut engine = TailEngine::open(&path).unwrap();
            engine.set_highlight_rules(vec![bookmarking("OutOfMemory")]);
            // CTRL + F2 on an automatic-only row dismisses it; F2 skips it.
            engine.toggle_bookmark(20);
            assert!(!engine.is_bookmarked(20));
            engine.bookmark_cursor = None;
            assert_eq!(engine.bookmark_next(11), Some(30));
            assert!(
                engine.bookmarks.is_empty(),
                "a dismissal is not a manual bookmark"
            );
            // A note turns an automatic bookmark into a manual one.
            engine.set_bookmark_note(40, "check this");
            assert!(engine.bookmarks.contains(&40) && !engine.is_auto_bookmark(40));
            // CTRL + F2 on a row both manual and automatic drops the manual one.
            engine.toggle_bookmark(40);
            assert!(engine.is_auto_bookmark(40) && engine.bookmark_note(40).is_none());
            // A rules change forgets the dismissals.
            engine.set_highlight_rules(vec![bookmarking("OutOfMemoryError")]);
            assert!(engine.is_bookmarked(20));
            // Clear bookmarks dismisses every current automatic one; later lines still count.
            engine.set_bookmark_note(3, "manual");
            engine.clear_bookmarks();
            assert!(!engine.has_bookmarks() && engine.bookmark_notes.is_empty());
            // Turning the option off removes them.
            engine.set_highlight_rules(vec![HighlightRule::new(
                "OutOfMemory",
                [255, 255, 255],
                [0, 0, 0],
                false,
            )]);
            assert!(engine.auto_bookmarks().is_empty());
        }

        #[test]
        fn the_cap_keeps_the_first_matches_and_says_so() {
            let dir = tempfile::tempdir().unwrap();
            let path = log_with_oom(dir.path(), DEFAULT_AUTO_BOOKMARK_MAX + 500, 1);
            let mut engine = TailEngine::open(&path).unwrap();
            engine.size_check_interval = Duration::ZERO;
            engine.set_highlight_rules(vec![bookmarking("OutOfMemory")]);
            assert_eq!(engine.auto_bookmarks().len(), DEFAULT_AUTO_BOOKMARK_MAX);
            assert_eq!(
                engine.auto_bookmarks().last(),
                Some(&(DEFAULT_AUTO_BOOKMARK_MAX - 1))
            );
            assert!(engine.auto_bookmarks_capped());
            append(&path, "OutOfMemoryError late\n");
            engine.poll_updates();
            assert_eq!(engine.auto_bookmarks().len(), DEFAULT_AUTO_BOOKMARK_MAX);

            // A custom cap (clamped to its bounds) recomputes at once.
            engine.set_auto_bookmark_max(150);
            assert_eq!(engine.auto_bookmarks().len(), 150);
            engine.set_auto_bookmark_max(1);
            assert_eq!(engine.auto_bookmarks().len(), 100, "at least 100");
            engine.set_auto_bookmark_max(20_000);
            assert_eq!(
                engine.auto_bookmarks().len(),
                DEFAULT_AUTO_BOOKMARK_MAX + 501
            );
            assert!(!engine.auto_bookmarks_capped());
        }

        #[test]
        fn the_background_scan_finds_what_the_synchronous_one_does() {
            let dir = tempfile::tempdir().unwrap();
            // 12,000 matches: past the default cap, so both stop at the same line.
            let path = log_with_oom(dir.path(), 60_000, 5);
            let mut sync = TailEngine::open(&path).unwrap();
            sync.set_highlight_rules(vec![bookmarking("OutOfMemory")]);
            let mut background = TailEngine::open_with_thresholds(&path, 0, 0).unwrap();
            background.set_highlight_rules(vec![bookmarking("OutOfMemory")]);
            settle(&mut background);
            assert_eq!(background.auto_bookmarks(), sync.auto_bookmarks());
            assert!(background.auto_bookmarks_capped() && sync.auto_bookmarks_capped());
        }

        #[test]
        fn lines_appended_while_the_scan_runs_are_bookmarked() {
            let dir = tempfile::tempdir().unwrap();
            let path = log_with_oom(dir.path(), 5_000, 50);
            let mut engine = TailEngine::open_with_thresholds(&path, 0, 0).unwrap();
            engine.size_check_interval = Duration::ZERO;
            settle(&mut engine);
            engine.set_highlight_rules(vec![bookmarking("OutOfMemory")]);
            assert!(
                engine.auto_scan_running(),
                "a worker covers the lines on file"
            );
            append(&path, "OutOfMemoryError one\nfine\nOutOfMemoryError two\n");
            engine.poll_updates();
            settle(&mut engine);
            let expected: BTreeSet<usize> = (0..5_000).step_by(50).chain([5_000, 5_002]).collect();
            assert_eq!(engine.auto_bookmarks(), &expected);
        }

        #[test]
        fn clear_also_dismisses_what_a_running_scan_finds_later() {
            let dir = tempfile::tempdir().unwrap();
            let path = log_with_oom(dir.path(), 5_000, 50);
            let mut engine = TailEngine::open_with_thresholds(&path, 0, 0).unwrap();
            engine.size_check_interval = Duration::ZERO;
            settle(&mut engine);
            engine.set_highlight_rules(vec![bookmarking("OutOfMemory")]);
            assert!(engine.auto_scan_running());
            // Nothing reported yet: the scan's matches arrive after the clear.
            engine.clear_bookmarks();
            settle(&mut engine);
            assert_eq!(engine.auto_bookmarks().len(), 100);
            assert!(
                !engine.has_bookmarks(),
                "every match below the clear is dismissed"
            );
            append(&path, "OutOfMemoryError after the clear\n");
            engine.poll_updates();
            settle(&mut engine);
            assert!(engine.is_auto_bookmark(5_000) && engine.has_bookmarks());
            // A note brings a dismissed row back as a manual bookmark.
            engine.set_bookmark_note(50, "back");
            assert!(engine.is_bookmarked(50));
        }

        #[test]
        fn lines_appended_during_the_scan_do_not_take_the_cap_from_earlier_matches() {
            let dir = tempfile::tempdir().unwrap();
            // 106 matches in the file, over the cap of 100.
            let path = log_with_oom(dir.path(), 200_000, 1_900);
            let mut expected = TailEngine::open(&path).unwrap();
            expected.auto_bookmark_max = 100;
            expected.set_highlight_rules(vec![bookmarking("OutOfMemory")]);
            assert!(expected.auto_bookmarks_capped());

            let mut engine = TailEngine::open_with_thresholds(&path, 0, 0).unwrap();
            engine.size_check_interval = Duration::ZERO;
            settle(&mut engine);
            engine.auto_bookmark_max = 100;
            engine.set_highlight_rules(vec![bookmarking("OutOfMemory")]);
            assert!(engine.auto_scan_running());
            append(&path, "OutOfMemoryError one\nOutOfMemoryError two\n");
            engine.poll_updates();
            settle(&mut engine);
            assert_eq!(engine.auto_bookmarks(), expected.auto_bookmarks());
            assert!(engine.auto_bookmarks_capped());
        }

        #[test]
        fn a_reload_closes_the_note_editor() {
            let dir = tempfile::tempdir().unwrap();
            let path = log_with_oom(dir.path(), 30, 10);
            let mut engine = TailEngine::open(&path).unwrap();
            engine.size_check_interval = Duration::ZERO;
            engine.open_note_editor(20);
            std::fs::write(&path, "short\n").unwrap();
            engine.poll_updates();
            assert!(engine.note_editor.is_none());
        }

        #[test]
        fn truncation_drops_bookmarks_notes_and_dismissals_and_matches_again() {
            let dir = tempfile::tempdir().unwrap();
            let path = log_with_oom(dir.path(), 30, 10);
            let mut engine = TailEngine::open(&path).unwrap();
            engine.size_check_interval = Duration::ZERO;
            engine.set_highlight_rules(vec![bookmarking("OutOfMemory")]);
            engine.set_bookmark_note(5, "note");
            engine.toggle_bookmark(10);
            std::fs::write(&path, "fine\nOutOfMemoryError\n").unwrap();
            engine.poll_updates();
            assert!(engine.bookmarks.is_empty() && engine.bookmark_notes.is_empty());
            assert!(engine.dismissed_auto_bookmarks().is_empty());
            assert_eq!(auto(&engine), vec![1]);
        }
    }
}

#[cfg(test)]
mod context_rebuild_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::Sender;

    /// `total` lines with a match on every tenth, filtered on the matches.
    fn engine(dir: &Path, total: usize) -> (PathBuf, TailEngine) {
        let path = dir.join("app.log");
        let text: String = (0..total)
            .map(|i| {
                if i % 10 == 0 {
                    format!("ERROR payment failed {i}\n")
                } else {
                    format!("DEBUG step {i}\n")
                }
            })
            .collect();
        std::fs::write(&path, text).unwrap();
        let mut engine = TailEngine::open(&path).unwrap();
        engine.set_include_filter("payment failed");
        (path, engine)
    }

    /// A rebuild for the engine's current `N` whose result the test sends by hand.
    fn held_rebuild(engine: &mut TailEngine) -> Sender<Option<ContextRanges>> {
        let (tx, rx) = channel();
        let matches: Arc<[usize]> = Arc::from(engine.filtered_lines.as_slice());
        engine.context_rebuild = Some(ContextRebuild {
            rx,
            covered: matches.len(),
            matches,
            cancel: Arc::new(AtomicBool::new(false)),
        });
        tx
    }

    fn rows(engine: &TailEngine) -> Vec<usize> {
        (0..engine.visible_line_count())
            .filter_map(|r| engine.get_actual_line_idx(r))
            .collect()
    }

    fn grep_c(n: usize, matches: &[usize], total: usize) -> Vec<usize> {
        (0..total)
            .filter(|&l| matches.iter().any(|&m| l + n >= m && l <= m + n))
            .collect()
    }

    fn wait_rebuild(engine: &mut TailEngine) {
        let start = Instant::now();
        while engine.context_rebuild.is_some() {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "rebuild not delivered"
            );
            engine.poll_updates();
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn an_append_leaves_a_pending_rebuild_running() {
        let dir = tempfile::tempdir().unwrap();
        let (path, mut engine) = engine(dir.path(), 100);
        engine.set_context_lines(1);
        // N goes to 3 on a worker the test holds back.
        engine.context_lines = 3;
        let tx = held_rebuild(&mut engine);
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        f.write_all(b"DEBUG a\nERROR payment failed late\nDEBUG b\n")
            .unwrap();
        drop(f);
        let start = Instant::now();
        while engine.total_lines() < 103 {
            assert!(start.elapsed() < Duration::from_secs(10), "append not seen");
            engine.poll_updates();
            std::thread::sleep(Duration::from_millis(5));
        }
        // Still pending, and the rows are still those of N = 1, the new match included.
        assert!(
            engine.context_rebuild.is_some(),
            "the append took the rebuild"
        );
        assert_eq!(engine.context_ranges.n(), 1);
        let mut matches: Vec<usize> = (0..100).step_by(10).collect();
        matches.push(101);
        assert_eq!(rows(&engine), grep_c(1, &matches, 103));

        // The worker's result covers the matches it read; the rest is added on arrival,
        // and the rows, the search and the groups follow, the top line kept (the view
        // is scrolled up: following the tail would pin it to the end instead).
        engine.follow_tail = false;
        engine.view_top_line = Some(40);
        let generation = engine.filter_generation;
        tx.send(Some(ContextRanges::build(3, &matches[..10])))
            .unwrap();
        engine.poll_updates();
        assert!(engine.context_rebuild.is_none());
        assert_eq!(rows(&engine), grep_c(3, &matches, 103));
        assert_ne!(engine.filter_generation, generation);
        assert_eq!(engine.pending_top_row, Some(engine.row_of_line_or_next(40)));
    }

    #[test]
    fn cutting_matches_the_worker_read_starts_it_again() {
        let dir = tempfile::tempdir().unwrap();
        let (_path, mut engine) = engine(dir.path(), 100);
        engine.context_rebuild_threshold = 0;
        engine.set_context_lines(2);
        let first_cancel = Arc::clone(&engine.context_rebuild.as_ref().unwrap().cancel);
        engine.truncate_filtered(4);
        assert!(
            first_cancel.load(Ordering::Relaxed),
            "the old build is stopped"
        );
        let rebuild = engine.context_rebuild.as_ref().expect("started again");
        assert_eq!(rebuild.covered, 4);
        wait_rebuild(&mut engine);
        assert_eq!(
            engine.context_ranges,
            ContextRanges::build(2, &[0, 10, 20, 30])
        );
        // Keeping every match the worker read is not a cut: nothing restarts.
        engine.context_lines = 5;
        let _tx = held_rebuild(&mut engine);
        engine.truncate_filtered(4);
        engine.truncate_filtered(10);
        assert_eq!(engine.context_rebuild.as_ref().unwrap().covered, 4);
    }

    #[test]
    fn a_newer_n_stops_the_previous_build_and_reuses_its_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let (_path, mut engine) = engine(dir.path(), 100);
        engine.context_rebuild_threshold = 0;
        let mut previous: Option<(Arc<AtomicBool>, Arc<[usize]>)> = None;
        for n in 1..=20u8 {
            engine.set_context_lines(n);
            let rebuild = engine.context_rebuild.as_ref().unwrap();
            if let Some((cancel, matches)) = previous.take() {
                assert!(
                    cancel.load(Ordering::Relaxed),
                    "N = {n}: superseded build runs on"
                );
                assert!(
                    Arc::ptr_eq(&matches, &rebuild.matches),
                    "N = {n}: matches copied again"
                );
            }
            previous = Some((Arc::clone(&rebuild.cancel), Arc::clone(&rebuild.matches)));
        }
        wait_rebuild(&mut engine);
        let matches: Vec<usize> = (0..100).step_by(10).collect();
        assert_eq!(rows(&engine), grep_c(20, &matches, 100));
    }
}

/// At most this many hidden ranges per stream: past it the two nearest are joined (the
/// lines between them are hidden too), so the list and the saved key stay small.
pub const MAX_HIDDEN_RANGES: usize = 1000;

/// `ranges` sorted, with overlapping and adjacent ones merged, then capped at
/// `MAX_HIDDEN_RANGES` by joining the ranges with the smallest gap between them.
pub fn merge_ranges(mut ranges: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    ranges.sort_unstable();
    let mut out: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (a, b) in ranges {
        match out.last_mut() {
            Some((_, end)) if a <= end.saturating_add(1) => *end = (*end).max(b),
            _ => out.push((a, b)),
        }
    }
    if out.len() > MAX_HIDDEN_RANGES {
        // Join across the smallest gaps, all chosen at once: the (len - cap) smallest
        // gaps by `select_nth_unstable`, then one pass (no quadratic merging).
        let drop = out.len() - MAX_HIDDEN_RANGES;
        let mut gaps: Vec<(usize, usize)> = (1..out.len())
            .map(|i| (out[i].0 - out[i - 1].1, i))
            .collect();
        gaps.select_nth_unstable(drop - 1);
        let mut join = vec![false; out.len()];
        for &(_, i) in &gaps[..drop] {
            join[i] = true;
        }
        let mut merged: Vec<(usize, usize)> = Vec::with_capacity(MAX_HIDDEN_RANGES);
        for (i, &(a, b)) in out.iter().enumerate() {
            match merged.last_mut() {
                Some((_, end)) if join[i] => *end = b,
                _ => merged.push((a, b)),
            }
        }
        out = merged;
    }
    out
}
