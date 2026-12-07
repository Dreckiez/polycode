use std::{
    ops::Range,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use gpui::{HighlightStyle, Rgba, StyledText};
use rquickjs::{Context, Function, Promise, Runtime};
use serde::Deserialize;

#[derive(Clone)]
pub(super) struct Span {
    pub(super) bytes: Range<usize>,
    token: (&'static str, u32),
}

impl Span {
    pub(super) fn color(&self) -> Rgba {
        super::theme::syntax(self.token.0, self.token.1)
    }
}

#[derive(Deserialize)]
struct Analysis {
    tokens: Vec<Token>,
    diagnostics: Vec<Diagnostic>,
    folds: Vec<FoldOffset>,
}

#[derive(Default)]
pub(super) struct DocumentAnalysis {
    pub(super) spans: Vec<Span>,
    pub(super) diagnostics: Vec<Diagnostic>,
    pub(super) folds: Vec<Fold>,
}

#[derive(Deserialize)]
struct FoldOffset {
    from: usize,
    to: usize,
}

pub(super) struct Fold {
    pub(super) header: usize,
    pub(super) hidden: Range<usize>,
}

#[derive(Deserialize)]
pub(super) struct Diagnostic {
    from: usize,
    to: usize,
    pub(super) message: String,
}

impl Diagnostic {
    pub(super) fn range(&self) -> Range<usize> {
        self.from..self.to
    }
}

#[derive(Deserialize)]
struct Token {
    from: usize,
    to: usize,
    kind: String,
}

#[derive(Deserialize, Default)]
pub(super) struct SearchResult {
    pub(super) matches: Vec<SearchMatch>,
    pub(super) invalid: bool,
}

#[derive(Deserialize)]
pub(super) struct SearchMatch {
    from: usize,
    to: usize,
    pub(super) insert: String,
}

impl SearchMatch {
    pub(super) fn range(&self) -> Range<usize> {
        self.from..self.to
    }
}

#[derive(Clone, Default, PartialEq, Eq)]
pub(super) struct SearchOptions {
    pub(super) case: bool,
    pub(super) word: bool,
    pub(super) regex: bool,
}

fn editor_context(source: &str, cancelled: Arc<AtomicBool>) -> Result<(Runtime, Context), String> {
    let runtime = Runtime::new().map_err(|error| error.to_string())?;
    runtime.set_memory_limit(64 * 1024 * 1024);
    runtime.set_max_stack_size(2 * 1024 * 1024);
    let budget = Duration::from_secs(source.len().div_ceil(64 * 1024).clamp(2, 30) as u64);
    let deadline = Instant::now() + budget;
    runtime.set_interrupt_handler(Some(Box::new(move || {
        cancelled.load(Ordering::Relaxed) || Instant::now() >= deadline
    })));
    let context = Context::full(&runtime).map_err(|error| error.to_string())?;
    Ok((runtime, context))
}

fn byte_offsets(source: &str) -> Option<Vec<usize>> {
    if source.is_ascii() {
        return None;
    }
    let mut offsets = Vec::with_capacity(source.len() + 1);
    for (at, value) in source.char_indices() {
        offsets.extend(std::iter::repeat_n(at, value.len_utf16()));
    }
    offsets.push(source.len());
    Some(offsets)
}

fn to_byte(offsets: Option<&[usize]>, source_len: usize, units: usize) -> usize {
    offsets.map_or(units.min(source_len), |offsets| {
        offsets.get(units).copied().unwrap_or(source_len)
    })
}

#[derive(Deserialize)]
pub(super) struct Completion {
    pub(super) label: String,
    pub(super) detail: String,
    pub(super) kind: String,
    pub(super) from: usize,
    pub(super) to: usize,
    pub(super) insert: String,
    pub(super) cursor: usize,
}

pub(super) fn completion(
    path: &str,
    source: &str,
    at: usize,
    explicit: bool,
    cancelled: Arc<AtomicBool>,
) -> Result<Vec<Completion>, String> {
    if cancelled.load(Ordering::Relaxed) || source.len() > 512 * 1024 {
        return Ok(Vec::new());
    }
    let (_runtime, context) = editor_context(source, cancelled)?;
    let json = context
        .with(|ctx| -> rquickjs::Result<String> {
            ctx.eval::<(), _>(include_str!("assets/native-editor.js"))?;
            let function: Function = ctx.globals().get("monocodeComplete")?;
            function
                .call::<_, Promise>((path, source, source[..at].encode_utf16().count(), explicit))?
                .finish()
        })
        .map_err(|error| error.to_string())?;
    let mut options: Vec<Completion> =
        serde_json::from_str(&json).map_err(|error| error.to_string())?;
    let offsets = byte_offsets(source);
    options.truncate(16);
    for option in &mut options {
        option.from = to_byte(offsets.as_deref(), source.len(), option.from);
        option.to = to_byte(offsets.as_deref(), source.len(), option.to);
        let offsets = byte_offsets(&option.insert);
        option.cursor = to_byte(offsets.as_deref(), option.insert.len(), option.cursor);
    }
    options.retain(|option| option.from <= at && at <= option.to);
    Ok(options)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Transformation {
    pub(super) formatted: String,
    pub(super) cursor_offset: usize,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Transform {
    Format,
    Emmet,
}

pub(super) fn transform(
    operation: Transform,
    path: &str,
    source: &str,
    at: usize,
    cancelled: Arc<AtomicBool>,
) -> Result<Option<Transformation>, String> {
    if cancelled.load(Ordering::Relaxed) || source.len() > 512 * 1024 {
        return Ok(None);
    }
    let (name, bundle) = match operation {
        Transform::Format => ("monocodeFormat", include_str!("assets/native-format.js")),
        Transform::Emmet => ("monocodeEmmet", include_str!("assets/native-editor.js")),
    };
    let (_runtime, context) = editor_context(source, cancelled)?;
    let json = context
        .with(|ctx| -> rquickjs::Result<String> {
            ctx.eval::<(), _>(bundle)?;
            let function: Function = ctx.globals().get(name)?;
            function
                .call::<_, Promise>((path, source, source[..at].encode_utf16().count()))?
                .finish()
        })
        .map_err(|error| error.to_string())?;
    let mut result: Option<Transformation> =
        serde_json::from_str(&json).map_err(|error| error.to_string())?;
    if let Some(result) = &mut result {
        let offsets = byte_offsets(&result.formatted);
        result.cursor_offset = to_byte(
            offsets.as_deref(),
            result.formatted.len(),
            result.cursor_offset,
        );
    }
    Ok(result)
}

pub(super) fn change_hunk(
    original: &str,
    current: &str,
    cursor: usize,
    selection: Range<usize>,
    stage: bool,
) -> Result<Option<String>, String> {
    if ![cursor, selection.start, selection.end]
        .into_iter()
        .all(|offset| current.is_char_boundary(offset))
    {
        return Err("The editor selection changed".into());
    }
    let stop = Arc::new(AtomicBool::new(false));
    let (_runtime, context) = editor_context(current, stop)?;
    let offset = |at: usize| current[..at].encode_utf16().count();
    let json = context
        .with(|ctx| -> rquickjs::Result<String> {
            ctx.eval::<(), _>(include_str!("assets/native-editor.js"))?;
            let change: Function = ctx.globals().get("monocodeChunkAction")?;
            change.call((
                original,
                current,
                offset(cursor),
                offset(selection.start),
                offset(selection.end),
                stage,
            ))
        })
        .map_err(|error| error.to_string())?;
    serde_json::from_str(&json).map_err(|error| error.to_string())
}

pub(super) fn search(
    source: &str,
    query: &str,
    replacement: &str,
    options: SearchOptions,
    cancelled: Arc<AtomicBool>,
) -> Result<SearchResult, String> {
    if query.is_empty() || cancelled.load(Ordering::Relaxed) {
        return Ok(SearchResult::default());
    }
    let (_runtime, context) = editor_context(source, cancelled)?;
    let raw = context
        .with(|ctx| -> rquickjs::Result<String> {
            ctx.eval::<(), _>(include_str!("assets/native-editor.js"))?;
            let function: Function = ctx.globals().get("monocodeSearch")?;
            function.call((
                source,
                query,
                replacement,
                options.case,
                options.word,
                options.regex,
            ))
        })
        .map_err(|error| error.to_string())?;
    let mut result: SearchResult = serde_json::from_str(&raw).map_err(|error| error.to_string())?;
    let offsets = byte_offsets(source);
    for found in &mut result.matches {
        found.from = to_byte(offsets.as_deref(), source.len(), found.from);
        found.to = to_byte(offsets.as_deref(), source.len(), found.to);
    }
    result.matches.retain(|found| found.from <= found.to);
    Ok(result)
}

pub(super) fn analyze(
    path: &str,
    source: &str,
    cancelled: Arc<AtomicBool>,
) -> Result<Vec<Span>, String> {
    Ok(analyze_document(path, source, cancelled)?.spans)
}

pub(super) fn analyze_document(
    path: &str,
    source: &str,
    cancelled: Arc<AtomicBool>,
) -> Result<DocumentAnalysis, String> {
    if source.is_empty() || cancelled.load(Ordering::Relaxed) {
        return Ok(DocumentAnalysis::default());
    }
    let (_runtime, context) = editor_context(source, cancelled)?;
    let json = context
        .with(|ctx| -> rquickjs::Result<String> {
            ctx.eval::<(), _>(include_str!("assets/native-editor.js"))?;
            let function: Function = ctx.globals().get("monocodeAnalyze")?;
            function
                .call::<_, Promise>((path, source, Option::<&str>::None))?
                .finish()
        })
        .map_err(|error| error.to_string())?;
    let mut analysis: Analysis = serde_json::from_str(&json).map_err(|error| error.to_string())?;
    let offsets = byte_offsets(source);
    let byte = |units: usize| to_byte(offsets.as_deref(), source.len(), units);
    let mut spans = Vec::with_capacity(analysis.tokens.len());
    for token in analysis.tokens {
        let bytes = byte(token.from)..byte(token.to);
        if !bytes.is_empty() {
            if let Some(token) = token.kind.split_whitespace().find_map(token_style) {
                spans.push(Span { bytes, token });
            }
        }
    }
    spans.sort_by_key(|span| (span.bytes.start, span.bytes.end));
    let mut end = 0;
    spans.retain(|span| {
        if span.bytes.start < end {
            return false;
        }
        end = span.bytes.end;
        true
    });
    let diagnostics = &mut analysis.diagnostics;
    diagnostics.truncate(128);
    for warning in diagnostics.iter_mut() {
        warning.from = byte(warning.from);
        warning.to = byte(warning.to).max(warning.from);
    }
    diagnostics.sort_by_key(|warning| warning.from);
    let mut folds: Vec<_> = analysis
        .folds
        .into_iter()
        .filter_map(|range| {
            let from = byte(range.from);
            let to = byte(range.to);
            if from >= to {
                return None;
            }
            let header = source[..from].rfind('\n').map_or(0, |at| at + 1);
            let start = from + source[from..to].find('\n')? + 1;
            // Keep the closing line visible where it contains syntax, such as "}".
            let end = start + source[start..to].rfind('\n').map_or(0, |at| at + 1);
            (start < end).then_some(Fold {
                header,
                hidden: start..end,
            })
        })
        .collect();
    folds.sort_by_key(|fold| (fold.header, std::cmp::Reverse(fold.hidden.end)));
    folds.dedup_by_key(|fold| fold.header);
    Ok(DocumentAnalysis {
        spans,
        diagnostics: analysis.diagnostics,
        folds,
    })
}

pub(super) fn highlighted(text: String, spans: &[Span]) -> StyledText {
    StyledText::new(text).with_highlights(spans.iter().map(|span| {
        (
            span.bytes.clone(),
            HighlightStyle {
                color: Some(span.color().into()),
                ..Default::default()
            },
        )
    }))
}

pub(super) fn highlighted_line(source: &str, range: Range<usize>, spans: &[Span]) -> StyledText {
    let first = spans.partition_point(|span| span.bytes.end <= range.start);
    let highlights = spans[first..]
        .iter()
        .take_while(|span| span.bytes.start < range.end)
        .map(|span| {
            (
                span.bytes.start.saturating_sub(range.start)
                    ..span.bytes.end.min(range.end) - range.start,
                HighlightStyle {
                    color: Some(span.color().into()),
                    ..Default::default()
                },
            )
        });
    StyledText::new(source[range.clone()].to_owned()).with_highlights(highlights)
}

fn token_style(class: &str) -> Option<(&'static str, u32)> {
    Some(match class {
        "var(--syntax-keyword)" => ("keyword", 0xc586c0),
        "var(--syntax-callable)" => ("callable", 0xdcdcaa),
        "var(--syntax-string)" => ("string", 0xce9178),
        "var(--syntax-type)" => ("type", 0x4ec9b0),
        "var(--syntax-number)" => ("number", 0xb5cea8),
        "var(--syntax-comment)" => ("comment", 0x6a9955),
        "var(--syntax-property)" => ("property", 0x9cdcfe),
        "var(--syntax-meta)" => ("meta", 0xd7ba7d),
        "var(--syntax-invalid)" => ("invalid", 0xf48771),
        "var(--color-markdown-heading)" => ("heading", 0xf9a8c9),
        _ => return None,
    })
}
