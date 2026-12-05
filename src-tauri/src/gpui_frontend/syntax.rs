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
    if source.is_empty() || cancelled.load(Ordering::Relaxed) {
        return Ok(Vec::new());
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
    let analysis: Analysis = serde_json::from_str(&json).map_err(|error| error.to_string())?;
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
    Ok(spans)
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
