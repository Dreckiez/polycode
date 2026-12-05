use std::{
    ops::Range,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use gpui::{rgb, HighlightStyle, StyledText};
use rquickjs::{Context, Function, Promise, Runtime};
use serde::Deserialize;

#[derive(Clone)]
pub(super) struct Span {
    pub(super) bytes: Range<usize>,
    pub(super) color: u32,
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

pub(super) fn analyze(
    path: &str,
    source: &str,
    cancelled: Arc<AtomicBool>,
) -> Result<Vec<Span>, String> {
    if source.is_empty() || cancelled.load(Ordering::Relaxed) {
        return Ok(Vec::new());
    }
    let runtime = Runtime::new().map_err(|error| error.to_string())?;
    runtime.set_memory_limit(64 * 1024 * 1024);
    runtime.set_max_stack_size(2 * 1024 * 1024);
    let budget = Duration::from_secs(source.len().div_ceil(64 * 1024).clamp(2, 30) as u64);
    let deadline = Instant::now() + budget;
    runtime.set_interrupt_handler(Some(Box::new(move || {
        cancelled.load(Ordering::Relaxed) || Instant::now() >= deadline
    })));
    let context = Context::full(&runtime).map_err(|error| error.to_string())?;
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
    let offsets = if source.is_ascii() {
        None
    } else {
        let mut offsets = Vec::with_capacity(source.len() + 1);
        for (at, value) in source.char_indices() {
            offsets.extend(std::iter::repeat_n(at, value.len_utf16()));
        }
        offsets.push(source.len());
        Some(offsets)
    };
    let byte = |units: usize| {
        offsets.as_ref().map_or(units.min(source.len()), |offsets| {
            offsets.get(units).copied().unwrap_or(source.len())
        })
    };
    let mut spans = Vec::with_capacity(analysis.tokens.len());
    for token in analysis.tokens {
        let bytes = byte(token.from)..byte(token.to);
        if !bytes.is_empty() {
            if let Some(color) = token.kind.split_whitespace().find_map(token_color) {
                spans.push(Span { bytes, color });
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
                color: Some(rgb(span.color).into()),
                ..Default::default()
            },
        )
    }))
}

fn token_color(class: &str) -> Option<u32> {
    Some(match class {
        "var(--syntax-keyword)" => 0xc586c0,
        "var(--syntax-callable)" => 0xdcdcaa,
        "var(--syntax-string)" => 0xce9178,
        "var(--syntax-type)" => 0x4ec9b0,
        "var(--syntax-number)" => 0xb5cea8,
        "var(--syntax-comment)" => 0x6a9955,
        "var(--syntax-property)" => 0x9cdcfe,
        "var(--syntax-meta)" => 0xd7ba7d,
        "var(--syntax-invalid)" => 0xf48771,
        "var(--color-markdown-heading)" => 0xf9a8c9,
        _ => return None,
    })
}
