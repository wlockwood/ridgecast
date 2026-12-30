//! Background worker and exact revision caching for bulk import parsing (PA15).

pub(crate) mod columns;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread;

use self::columns::TableMapping;
use crate::app::ui::{
    BulkParseResult, CompiledBulkRegex, RegexOptions,
    bulk_tags::{self, Delimiter},
    extract_bulk_nodes_with_regex, parse_pattern_to_regex, parse_raw_regex,
};

/// Inline multiline editor limit (bytes). Inputs larger than this use a bounded read-only preview
/// so egui does not shape and tessellate megabytes of text on every frame.
pub(crate) const INLINE_EDIT_MAX_BYTES: usize = 16 * 1024;
/// Inline multiline editor limit (physical lines).
pub(crate) const INLINE_EDIT_MAX_LINES: usize = 200;
/// Inline multiline editor limit for a single very long line (chars).
pub(crate) const INLINE_EDIT_MAX_LINE_CHARS: usize = 2_000;
/// Number of lines shown in the large-input read-only preview.
pub(crate) const LARGE_PREVIEW_LINES: usize = 20;
/// Maximum characters shown per line in the large-input read-only preview.
pub(crate) const LARGE_PREVIEW_LINE_CHARS: usize = 240;
/// Maximum input size for synchronous UI-thread line counting.
const EXACT_UI_LINE_COUNT_MAX_BYTES: usize = 256 * 1024;
/// Threshold above which old input strings are dropped on a background thread.
pub(crate) const OFF_THREAD_DROP_BYTES: usize = 64 * 1024;

/// How the Bulk Add Nodes dialog interprets pasted data.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(crate) enum BulkAddMode {
    #[default]
    TagPattern,
    Regex,
    TableColumns,
}

/// Mode-specific parsing inputs passed into [`BulkParseManager::update`].
#[derive(Clone)]
pub(crate) enum BulkParseSource<'a> {
    TagPattern(&'a str),
    Regex {
        pattern: &'a str,
        options: RegexOptions,
    },
    Table(&'a TableMapping),
}

enum WorkerSource {
    TagPattern(String),
    Regex {
        pattern: String,
        options: RegexOptions,
    },
    Table(TableMapping),
}

/// Bounded summary of the pasted input, computed once per `text_rev` without scanning huge inputs
/// unboundedly on the UI thread.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct BulkInputSummary {
    pub byte_len: usize,
    pub exact_line_count: Option<usize>,
    pub is_large: bool,
    pub preview_lines: Vec<String>,
    pub has_more_lines: bool,
    pub suggested_table_delimiter: Option<Delimiter>,
}

/// Revision-keyed cache for [`BulkInputSummary`].
#[derive(Default)]
pub(crate) struct BulkInputSummaryCache {
    cached_rev: Option<u64>,
    summary: BulkInputSummary,
}

impl BulkInputSummaryCache {
    pub(crate) fn clear(&mut self) {
        self.cached_rev = None;
        self.summary = BulkInputSummary::default();
    }

    pub(crate) fn get(&mut self, text: &str, text_rev: u64) -> &BulkInputSummary {
        if self.cached_rev != Some(text_rev) {
            self.summary = summarize_bulk_input(text);
            self.cached_rev = Some(text_rev);
        }
        &self.summary
    }
}

fn truncate_preview_line(line: &str, max_chars: usize) -> (String, bool) {
    let mut chars = line.chars();
    let kept: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        let short: String = kept.chars().take(max_chars.saturating_sub(1)).collect();
        (format!("{short}…"), true)
    } else {
        (kept, false)
    }
}

fn summarize_bulk_input(text: &str) -> BulkInputSummary {
    if text.is_empty() {
        return BulkInputSummary {
            exact_line_count: Some(0),
            ..Default::default()
        };
    }

    let byte_len = text.len();
    let exact_line_count = (byte_len <= EXACT_UI_LINE_COUNT_MAX_BYTES)
        .then(|| bulk_tags::count_lines_cancellable(text, None).unwrap_or(0));

    let prefix = bulk_tags::bounded_prefix(text, bulk_tags::UI_SAMPLE_MAX_BYTES);
    let prefix_truncated = prefix.len() < text.len();

    let mut preview_lines = Vec::new();
    let mut prefix_line_count = 0usize;
    let mut saw_long_line = false;

    let bytes = prefix.as_bytes();
    let mut pos = 0usize;
    while pos < bytes.len() {
        let start = pos;
        while pos < bytes.len() && bytes[pos] != b'\r' && bytes[pos] != b'\n' {
            pos += 1;
        }
        let line = &prefix[start..pos];
        if pos < bytes.len() {
            pos += if bytes[pos] == b'\r' && bytes.get(pos + 1) == Some(&b'\n') {
                2
            } else {
                1
            };
        }

        prefix_line_count += 1;
        if line.chars().nth(INLINE_EDIT_MAX_LINE_CHARS).is_some() {
            saw_long_line = true;
        }
        if preview_lines.len() < LARGE_PREVIEW_LINES {
            let (truncated, _) = truncate_preview_line(line, LARGE_PREVIEW_LINE_CHARS);
            preview_lines.push(truncated);
        }
        if prefix_line_count > INLINE_EDIT_MAX_LINES {
            break;
        }
    }

    let is_large = byte_len > INLINE_EDIT_MAX_BYTES
        || prefix_line_count > INLINE_EDIT_MAX_LINES
        || saw_long_line;
    let has_more_lines = prefix_truncated || prefix_line_count > LARGE_PREVIEW_LINES;

    let suggested_table_delimiter = detect_headered_table_delimiter(prefix);

    BulkInputSummary {
        byte_len,
        exact_line_count,
        is_large,
        preview_lines,
        has_more_lines,
        suggested_table_delimiter,
    }
}

fn detect_headered_table_delimiter(prefix: &str) -> Option<Delimiter> {
    if prefix.trim().is_empty() {
        return None;
    }
    const EXPLICIT: [Delimiter; 4] = [
        Delimiter::Tab,
        Delimiter::Comma,
        Delimiter::Semicolon,
        Delimiter::Pipe,
    ];
    for delim in EXPLICIT {
        let rows = bulk_tags::sample_rows(prefix, delim, 2);
        if rows.len() >= 2
            && rows[1].len() >= 2
            && let Some(first) = rows.first()
        {
            let tags: Vec<&str> = first
                .iter()
                .filter_map(|cell| bulk_tags::guess_tag_for_header(cell))
                .collect();
            if tags.contains(&"lat") && tags.contains(&"lon") {
                return Some(delim);
            }
        }
    }
    None
}

/// State of the parse result: either Ready with the complete parse result, or Pending while a
/// worker is still running (the caller keeps showing its last result and waits for a repaint).
#[derive(Clone)]
pub(crate) enum BulkParseStatus {
    Ready(Arc<BulkParseResult>),
    Pending,
}

/// A worker's answer, tagged with the revisions it parsed so a superseded one can be recognised.
/// `compiled` is `Some` only when the worker had to compile the pattern itself.
struct WorkerResponse {
    pattern_rev: u64,
    text_rev: u64,
    compiled: Option<Result<CompiledBulkRegex, String>>,
    result: Arc<BulkParseResult>,
}

struct ActiveJob {
    pattern_rev: u64,
    text_rev: u64,
    cancel: Arc<AtomicBool>,
    receiver: Receiver<WorkerResponse>,
}

struct ClipboardPaste {
    text_rev: u64,
    receiver: Receiver<Result<String, String>>,
}

impl ActiveJob {
    fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// Bounded cache for Column Picker metadata, keyed by the text revision and delimiter.
#[derive(Default)]
pub(crate) struct ColumnPickerCache {
    text_rev: u64,
    first_line: String,

    sample_key: Option<(u64, Delimiter)>,
    sample_rows: Vec<Vec<String>>,
    header_row: bool,
    max_columns: usize,
}

impl ColumnPickerCache {
    pub(crate) fn clear(&mut self) {
        self.text_rev = 0;
        self.first_line.clear();
        self.sample_key = None;
        self.sample_rows.clear();
        self.header_row = false;
        self.max_columns = 0;
    }

    /// Suggests a separator only when the first data line changes, preserving manual selections
    /// while editing the rest of the table.
    pub(crate) fn suggest_delimiter(&mut self, text: &str, text_rev: u64) -> Option<Delimiter> {
        if self.text_rev == text_rev {
            return None;
        }
        self.text_rev = text_rev;
        let bounded = bulk_tags::bounded_prefix(text, bulk_tags::UI_SAMPLE_MAX_BYTES);
        let first_line = bulk_tags::first_data_line(bounded).unwrap_or_default();
        if self.first_line == first_line {
            return None;
        }
        self.first_line = first_line.to_owned();
        Some(bulk_tags::detect_delimiter(bounded))
    }

    /// Returns up to 10 sample rows split on `delim`, whether the first looks like a header,
    /// and the widest column count seen in the sample.
    pub(crate) fn get_sample_rows<'a>(
        &'a mut self,
        text: &str,
        text_rev: u64,
        delim: Delimiter,
    ) -> (&'a [Vec<String>], bool, usize) {
        if self.sample_key != Some((text_rev, delim)) {
            let rows = bulk_tags::sample_rows(text, delim, 10);
            let header_row = rows
                .first()
                .map(|r| bulk_tags::looks_like_header(r))
                .unwrap_or(false);
            let max_columns = rows.iter().map(Vec::len).max().unwrap_or(0);
            self.sample_rows = rows;
            self.header_row = header_row;
            self.max_columns = max_columns;
            self.sample_key = Some((text_rev, delim));
        }
        (&self.sample_rows, self.header_row, self.max_columns)
    }
}

/// Manages compilation and parsing caching, background execution, and revision tracking.
///
/// The owner bumps `pattern_rev` for pattern, mode, or column changes and `text_rev` for text edits.
/// Results are accepted only if they match the current pair, so out-of-date workers cannot overwrite a
/// newer answer. Revisions start at 1 so the cached revision 0 means "nothing cached".
pub(crate) struct BulkParseManager {
    pub inventory: Option<crate::app::ui::menu_bar::inventory::Dialog>,
    pub pattern_rev: u64,
    pub text_rev: u64,

    cached_pattern_rev: u64,
    cached_compiled: Option<Result<CompiledBulkRegex, String>>,

    cached_text: Option<(u64, Arc<str>)>,

    cached_result_rev: Option<(u64, u64)>,
    cached_result: Option<Arc<BulkParseResult>>,

    active_job: Option<ActiveJob>,
    clipboard_paste: Option<ClipboardPaste>,
    pub column_cache: ColumnPickerCache,
    pub input_summary: BulkInputSummaryCache,
}

impl Default for BulkParseManager {
    fn default() -> Self {
        Self {
            inventory: None,
            pattern_rev: 1,
            text_rev: 1,
            cached_pattern_rev: 0,
            cached_compiled: None,
            cached_text: None,
            cached_result_rev: None,
            cached_result: None,
            active_job: None,
            clipboard_paste: None,
            column_cache: ColumnPickerCache::default(),
            input_summary: BulkInputSummaryCache::default(),
        }
    }
}

impl BulkParseManager {
    /// Pre-compiles `initial_pattern` so the first parse can skip compilation; an invalid
    /// pattern is left for `update` to report.
    pub(crate) fn new(initial_pattern: &str) -> Self {
        let mut mgr = Self::default();
        if let Ok(compiled) = parse_pattern_to_regex(initial_pattern) {
            mgr.cached_pattern_rev = 1;
            mgr.cached_compiled = Some(Ok(compiled));
        }
        mgr
    }

    pub(crate) fn cached_result(&self) -> Option<Arc<BulkParseResult>> {
        self.cached_result.clone()
    }

    /// Inventory tables have no valid_nodes. Retire their separately allocated
    /// strings and attribute maps off the UI on replacement as well as reset.
    fn replace_result(&mut self, result: Option<Arc<BulkParseResult>>) {
        if let Some(old) = std::mem::replace(&mut self.cached_result, result)
            && (!old.inventory.is_empty() || old.valid_nodes.len() > 256)
        {
            thread::spawn(move || drop(old));
        }
    }

    pub(crate) fn result_is_current(&self) -> bool {
        self.cached_result_rev == Some((self.pattern_rev, self.text_rev))
    }

    pub(crate) fn clipboard_pending(&self) -> bool {
        self.clipboard_paste.is_some()
    }

    pub(crate) fn request_clipboard_paste(&mut self, ctx: &egui::Context) {
        if self.clipboard_pending() {
            return;
        }
        let (sender, receiver) = mpsc::channel();
        let ctx = ctx.clone();
        self.clipboard_paste = Some(ClipboardPaste {
            text_rev: self.text_rev,
            receiver,
        });
        thread::spawn(move || {
            let result = arboard::Clipboard::new()
                .and_then(|mut clipboard| clipboard.get_text())
                .map_err(|error| format!("Could not paste text from the clipboard: {error}"));
            let _ = sender.send(result);
            ctx.request_repaint();
        });
    }

    pub(crate) fn poll_clipboard_paste(&mut self) -> Option<Result<String, String>> {
        let paste = self.clipboard_paste.as_ref()?;
        let current = paste.text_rev == self.text_rev;
        let result = match paste.receiver.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err("Clipboard reader disconnected.".to_owned())
            }
        };
        self.clipboard_paste = None;
        current.then_some(result)
    }

    /// Cancels any running parse and discards it. Dropping the job (which may hold a large result)
    /// happens on another thread to keep it off the caller's UI thread.
    pub(crate) fn cancel_active(&mut self) {
        self.clipboard_paste = None;
        if let Some(job) = self.active_job.take() {
            job.cancel();
            thread::spawn(move || drop(job));
        }
    }

    /// Resets cached input metadata and results when the pasted text is cleared or replaced.
    pub(crate) fn clear_for_text_reset(&mut self) {
        self.cancel_active();
        self.column_cache.clear();
        self.input_summary.clear();
        self.cached_result_rev = None;
        self.replace_result(None);
        if let Some((_, old)) = self.cached_text.take()
            && old.len() > OFF_THREAD_DROP_BYTES
        {
            thread::spawn(move || drop(old));
        }
    }

    fn get_or_update_text_arc(&mut self, text: &str) -> Arc<str> {
        if let Some((rev, arc)) = &self.cached_text
            && *rev == self.text_rev
        {
            return Arc::clone(arc);
        }
        let arc: Arc<str> = Arc::from(text);
        if let Some((_, old)) = self.cached_text.replace((self.text_rev, Arc::clone(&arc)))
            && old.len() > OFF_THREAD_DROP_BYTES
        {
            thread::spawn(move || drop(old));
        }
        arc
    }

    /// Evaluates or polls the parse result for the current inputs and revisions.
    ///
    /// Called every frame from the UI thread. It never parses large text inline: cached results and
    /// empty text return immediately, anything else starts (or keeps waiting on) a cancellable
    /// worker that requests a repaint when done.
    pub(crate) fn update(
        &mut self,
        source: BulkParseSource<'_>,
        text: &str,
        ctx: &egui::Context,
    ) -> BulkParseStatus {
        // Poll in-progress worker job if one exists.
        if let Some(active) = &self.active_job {
            match active.receiver.try_recv() {
                Ok(resp) => {
                    if resp.pattern_rev == self.pattern_rev && resp.text_rev == self.text_rev {
                        if let Some(comp) = resp.compiled {
                            self.cached_pattern_rev = resp.pattern_rev;
                            self.cached_compiled = Some(comp);
                        }
                        self.cached_result_rev = Some((self.pattern_rev, self.text_rev));
                        self.replace_result(Some(resp.result));
                        self.active_job = None;
                    } else {
                        // Stale completion from an earlier revision; discard payload on background thread.
                        let stale = resp.result;
                        thread::spawn(move || drop(stale));
                        self.active_job = None;
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.active_job = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }

        // Return immediately if cached result matches current revisions.
        if self.cached_result_rev == Some((self.pattern_rev, self.text_rev))
            && let Some(res) = &self.cached_result
        {
            return BulkParseStatus::Ready(res.clone());
        }

        let is_table = matches!(source, BulkParseSource::Table(_));

        // Check if pattern compilation has already failed for this pattern revision.
        if !is_table
            && self.cached_pattern_rev == self.pattern_rev
            && let Some(Err(err)) = &self.cached_compiled
        {
            let res = Arc::new(BulkParseResult {
                pattern_error: Some(err.clone()),
                ..Default::default()
            });
            self.cached_result_rev = Some((self.pattern_rev, self.text_rev));
            self.replace_result(Some(res.clone()));
            return BulkParseStatus::Ready(res);
        }

        // Empty text is handled synchronously without spawning a background worker.
        if text.trim().is_empty() {
            let input_line_count = if text.len() <= EXACT_UI_LINE_COUNT_MAX_BYTES {
                bulk_tags::count_lines_cancellable(text, None).unwrap_or(0)
            } else {
                0
            };
            let res = match source {
                BulkParseSource::Table(_) => BulkParseResult {
                    input_line_count,
                    ..Default::default()
                },
                BulkParseSource::TagPattern(pattern) => {
                    if self.cached_pattern_rev != self.pattern_rev {
                        self.cached_pattern_rev = self.pattern_rev;
                        self.cached_compiled = Some(parse_pattern_to_regex(pattern));
                    }
                    empty_text_regex_result(&self.cached_compiled, input_line_count)
                }
                BulkParseSource::Regex { pattern, options } => {
                    if self.cached_pattern_rev != self.pattern_rev {
                        self.cached_pattern_rev = self.pattern_rev;
                        self.cached_compiled = Some(parse_raw_regex(pattern, &options));
                    }
                    empty_text_regex_result(&self.cached_compiled, input_line_count)
                }
            };

            let res = Arc::new(res);
            self.cached_result_rev = Some((self.pattern_rev, self.text_rev));
            self.replace_result(Some(res.clone()));
            return BulkParseStatus::Ready(res);
        }

        // If an active job is already processing the current revisions, return Pending.
        if let Some(active) = &self.active_job
            && active.pattern_rev == self.pattern_rev
            && active.text_rev == self.text_rev
        {
            return BulkParseStatus::Pending;
        }

        // Cancel previous obsolete job if active.
        if let Some(old_job) = self.active_job.take() {
            old_job.cancel();
            thread::spawn(move || drop(old_job));
        }

        // Spawn worker for current revisions.
        let compiled = if !is_table && self.cached_pattern_rev == self.pattern_rev {
            match &self.cached_compiled {
                Some(Ok(compiled)) => Some(compiled.clone()),
                _ => None,
            }
        } else {
            None
        };

        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let worker_source = match source {
            BulkParseSource::TagPattern(pattern) => WorkerSource::TagPattern(pattern.to_string()),
            BulkParseSource::Regex { pattern, options } => WorkerSource::Regex {
                pattern: pattern.to_string(),
                options,
            },
            BulkParseSource::Table(table) => WorkerSource::Table(table.clone()),
        };
        let text_arc = self.get_or_update_text_arc(text);
        let cancel_worker = cancel.clone();
        let p_rev = self.pattern_rev;
        let t_rev = self.text_rev;
        let ctx_clone = ctx.clone();

        thread::spawn(move || {
            if cancel_worker.load(Ordering::Relaxed) {
                return;
            }
            if let WorkerSource::Table(table) = worker_source {
                if let Some(parsed) = columns::parse_table(
                    &text_arc,
                    table.delimiter,
                    table.has_header,
                    &table.columns,
                    &cancel_worker,
                ) {
                    let _ = tx.send(WorkerResponse {
                        pattern_rev: p_rev,
                        text_rev: t_rev,
                        compiled: None,
                        result: Arc::new(parsed),
                    });
                    ctx_clone.request_repaint();
                }
                return;
            }
            let (compiled, newly_compiled) = match compiled {
                Some(compiled) => (compiled, None),
                None => {
                    let comp_res = match &worker_source {
                        WorkerSource::TagPattern(pattern) => parse_pattern_to_regex(pattern),
                        WorkerSource::Regex { pattern, options } => {
                            parse_raw_regex(pattern, options)
                        }
                        WorkerSource::Table(_) => unreachable!(),
                    };
                    match comp_res {
                        Ok(compiled) => (compiled.clone(), Some(Ok(compiled))),
                        Err(err) => {
                            let res = Arc::new(BulkParseResult {
                                pattern_error: Some(err.clone()),
                                ..Default::default()
                            });
                            let _ = tx.send(WorkerResponse {
                                pattern_rev: p_rev,
                                text_rev: t_rev,
                                compiled: Some(Err(err)),
                                result: res,
                            });
                            ctx_clone.request_repaint();
                            return;
                        }
                    }
                }
            };

            if cancel_worker.load(Ordering::Relaxed) {
                return;
            }

            if let Some(parsed) =
                extract_bulk_nodes_with_regex(&compiled, &text_arc, Some(&cancel_worker))
            {
                let _ = tx.send(WorkerResponse {
                    pattern_rev: p_rev,
                    text_rev: t_rev,
                    compiled: newly_compiled,
                    result: Arc::new(parsed),
                });
                ctx_clone.request_repaint();
            }
        });

        self.active_job = Some(ActiveJob {
            pattern_rev: self.pattern_rev,
            text_rev: self.text_rev,
            cancel,
            receiver: rx,
        });

        BulkParseStatus::Pending
    }
}

fn empty_text_regex_result(
    compiled: &Option<Result<CompiledBulkRegex, String>>,
    input_line_count: usize,
) -> BulkParseResult {
    match compiled {
        Some(Ok(compiled)) => BulkParseResult {
            used_tags: compiled.used_tags.clone(),
            capture_summary: Some(compiled.summary.clone()),
            compiled_regex: Some(compiled.regex_source.clone()),
            input_line_count,
            ..Default::default()
        },
        Some(Err(err)) => BulkParseResult {
            pattern_error: Some(err.clone()),
            input_line_count,
            ..Default::default()
        },
        None => BulkParseResult {
            input_line_count,
            ..Default::default()
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bulk_clipboard_reply_does_not_overwrite_newer_edits() {
        let mut manager = BulkParseManager::default();
        let (sender, receiver) = mpsc::channel();
        manager.clipboard_paste = Some(ClipboardPaste {
            text_rev: manager.text_rev,
            receiver,
        });
        manager.text_rev += 1;
        sender
            .send(Ok("old clipboard contents".to_owned()))
            .unwrap();

        assert!(manager.poll_clipboard_paste().is_none());
        assert!(!manager.clipboard_pending());
    }

    #[test]
    fn cache_reuse_on_unchanged_revision() {
        let mut mgr = BulkParseManager::new("$lat, $lon");
        let ctx = egui::Context::default();

        let pattern = "$lat, $lon";
        let text = "45.8, -120.3\n46.1, -121.5\n";

        // First frame: initiates worker
        let status = mgr.update(BulkParseSource::TagPattern(pattern), text, &ctx);
        assert!(matches!(status, BulkParseStatus::Pending));

        // Wait a moment for worker thread to complete
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let res1 = loop {
            if let BulkParseStatus::Ready(res) =
                mgr.update(BulkParseSource::TagPattern(pattern), text, &ctx)
            {
                break res;
            }
            assert!(std::time::Instant::now() < deadline, "worker timed out");
            std::thread::sleep(std::time::Duration::from_millis(2));
        };
        assert_eq!(res1.valid_nodes.len(), 2);

        // Third frame: unchanged revisions, must return identical Arc pointer (zero allocations)
        let status2 = mgr.update(BulkParseSource::TagPattern(pattern), text, &ctx);
        let res2 = match status2 {
            BulkParseStatus::Ready(res) => res,
            BulkParseStatus::Pending => panic!("Expected Ready"),
        };
        assert!(Arc::ptr_eq(&res1, &res2));
    }

    #[test]
    fn text_edit_reuses_compiled_regex() {
        let mut mgr = BulkParseManager::new("$lat, $lon");
        let ctx = egui::Context::default();

        let pattern = "$lat, $lon";
        let text1 = "45.8, -120.3\n";

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !matches!(
            mgr.update(BulkParseSource::TagPattern(pattern), text1, &ctx),
            BulkParseStatus::Ready(_)
        ) {
            assert!(std::time::Instant::now() < deadline, "worker timed out");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }

        assert!(mgr.cached_compiled.is_some());
        let initial_comp_rev = mgr.cached_pattern_rev;

        // Change text only -> increment text_rev
        mgr.text_rev += 1;
        let text2 = "45.8, -120.3\n47.1, -122.3\n";
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let res = loop {
            if let BulkParseStatus::Ready(res) =
                mgr.update(BulkParseSource::TagPattern(pattern), text2, &ctx)
            {
                break res;
            }
            assert!(std::time::Instant::now() < deadline, "worker timed out");
            std::thread::sleep(std::time::Duration::from_millis(2));
        };

        assert_eq!(res.valid_nodes.len(), 2);
        // Compiled pattern revision remained unchanged (reused!)
        assert_eq!(mgr.cached_pattern_rev, initial_comp_rev);
    }

    #[test]
    fn invalid_pattern_caches_error() {
        let mut mgr = BulkParseManager::default();
        let ctx = egui::Context::default();

        let pattern = "invalid ( pattern";
        let text = "45.8, -120.3\n";

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let res = loop {
            if let BulkParseStatus::Ready(res) =
                mgr.update(BulkParseSource::TagPattern(pattern), text, &ctx)
            {
                break res;
            }
            assert!(std::time::Instant::now() < deadline, "worker timed out");
            std::thread::sleep(std::time::Duration::from_millis(2));
        };

        assert!(res.pattern_error.is_some());
        assert!(res.valid_nodes.is_empty());
    }

    #[test]
    fn table_mapping_changes_invalidate_the_previous_preview() {
        use columns::ColumnMapping::{Attribute, Tag};

        let mut mgr = BulkParseManager::new("$lat, $lon");
        let ctx = egui::Context::default();
        let text = "45.8,-120.3,Morgan Lee";
        let mut table = TableMapping {
            columns: vec![Tag("lat"), Tag("lon"), Attribute("Contact".into())],
            ..Default::default()
        };
        mgr.pattern_rev += 1;
        assert!(matches!(
            mgr.update(BulkParseSource::Table(&table), text, &ctx),
            BulkParseStatus::Pending
        ));
        table.columns[2] = Attribute("Point of contact".into());
        mgr.pattern_rev += 1;
        assert!(matches!(
            mgr.update(BulkParseSource::Table(&table), text, &ctx),
            BulkParseStatus::Pending
        ));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if let BulkParseStatus::Ready(preview) =
                mgr.update(BulkParseSource::Table(&table), text, &ctx)
            {
                let attributes = &preview.valid_nodes[0].attributes;
                assert_eq!(attributes.len(), 1);
                assert_eq!(attributes["Point of contact"], "Morgan Lee");
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "table worker timed out"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    #[test]
    fn raw_regex_worker_parses_and_reports_summary() {
        let mut mgr = BulkParseManager::default();
        let ctx = egui::Context::default();
        mgr.pattern_rev += 1;
        let source = BulkParseSource::Regex {
            pattern: r"SITE (?<name>\w+) @ (?<lat>[-+]?\d+\.\d+), (?<lon>[-+]?\d+\.\d+)",
            options: RegexOptions {
                case_insensitive: true,
                dot_matches_new_line: false,
            },
        };
        let text = "site Alpha @ 45.8, -120.3\nsite Beta @ 46.1, -121.5\n";
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let res = loop {
            if let BulkParseStatus::Ready(res) = mgr.update(source.clone(), text, &ctx) {
                break res;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "regex worker timed out"
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        };
        assert_eq!(res.valid_nodes.len(), 2);
        assert_eq!(res.valid_nodes[0].name.as_deref(), Some("Alpha"));
        assert_eq!(res.input_line_count, 2);
        let summary = res.capture_summary.as_ref().unwrap();
        assert!(summary.uses_named_coords);
        assert_eq!(summary.bound_tags, vec!["name", "lat", "lon"]);
    }

    #[test]
    fn large_input_summary_bounds_preview_and_detects_tables_without_false_positives() {
        let mut cache = BulkInputSummaryCache::default();

        // > 200 lines -> large input, preview bounded to LARGE_PREVIEW_LINES
        let mut csv = String::from("Name,Latitude,Longitude\n");
        for i in 0..260 {
            csv.push_str(&format!("Site {i},45.{i:03},-120.{i:03}\n"));
        }
        let summary = cache.get(&csv, 1);
        assert!(summary.is_large);
        assert!(summary.has_more_lines);
        assert_eq!(summary.preview_lines.len(), LARGE_PREVIEW_LINES);
        assert_eq!(summary.exact_line_count, Some(261));
        assert_eq!(summary.suggested_table_delimiter, Some(Delimiter::Comma));

        // Single huge line > 2000 chars -> large input with truncated line preview
        let long_line = "x".repeat(INLINE_EDIT_MAX_LINE_CHARS + 500);
        let summary = cache.get(&long_line, 2);
        assert!(summary.is_large);
        assert_eq!(summary.preview_lines.len(), 1);
        assert_eq!(
            summary.preview_lines[0].chars().count(),
            LARGE_PREVIEW_LINE_CHARS
        );
        assert_eq!(summary.suggested_table_delimiter, None);

        // > 16 KiB input -> large input
        let big_bytes = "45.8, -120.3\n".repeat(1_500);
        assert!(big_bytes.len() > INLINE_EDIT_MAX_BYTES);
        let summary = cache.get(&big_bytes, 3);
        assert!(summary.is_large);
        assert_eq!(summary.suggested_table_delimiter, None);

        // JSON/prose must not falsely trigger table suggestion
        let json = "[{\"latitude\": 45.8, \"longitude\": -120.3}, {\"latitude\": 46.0, \"longitude\": -121.0}]";
        let summary = cache.get(json, 4);
        assert!(!summary.is_large);
        assert_eq!(summary.suggested_table_delimiter, None);
    }

    #[test]
    fn column_picker_clear_resets_delimiter_suggestion() {
        let mut mgr = BulkParseManager::default();
        assert_eq!(
            mgr.column_cache
                .suggest_delimiter("a,b,c\n1,2,3", mgr.text_rev),
            Some(Delimiter::Comma)
        );
        mgr.clear_for_text_reset();
        mgr.text_rev += 1;
        assert_eq!(
            mgr.column_cache
                .suggest_delimiter("a,b,c\n1,2,3", mgr.text_rev),
            Some(Delimiter::Comma)
        );
    }

    #[test]
    fn text_arc_is_reused_when_only_pattern_revision_changes() {
        let mut mgr = BulkParseManager::new("$lat, $lon");
        let ctx = egui::Context::default();
        let text = "45.8, -120.3\n";
        let _ = mgr.update(BulkParseSource::TagPattern("$lat, $lon"), text, &ctx);
        let first_ptr = Arc::as_ptr(&mgr.cached_text.as_ref().unwrap().1);

        mgr.pattern_rev += 1;
        let _ = mgr.update(BulkParseSource::TagPattern("$lon, $lat"), text, &ctx);
        let second_ptr = Arc::as_ptr(&mgr.cached_text.as_ref().unwrap().1);
        assert_eq!(first_ptr, second_ptr);
    }
}
