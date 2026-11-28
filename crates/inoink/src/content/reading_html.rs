//! Bound the HTML5 tree builder while it parses an untrusted linked page.

use crate::error::{Error, Result};
use html5ever::tokenizer::{BufferQueue, Token, TokenSink, TokenSinkResult, Tokenizer, TokenizerOpts};
use html5ever::tree_builder::{create_element, Tracer, TreeBuilder, TreeSink};
use html5ever::{local_name, ns, QualName, TokenizerResult};
use markup5ever_rcdom::{Handle, RcDom};
use std::cell::Cell;

// Includes open elements, active formatting elements (even when no longer open) and a few
// fixed handles. This is a parser work limit, separate from the shallower output walk limits.
const MAX_PARSER_HANDLES: usize = 128;
const CHUNK_BYTES: usize = 8 * 1024;

#[derive(Default)]
struct HandleCount(Cell<usize>);

impl Tracer for HandleCount {
    type Handle = Handle;

    fn trace_handle(&self, _: &Handle) {
        self.0.set(self.0.get() + 1);
    }
}

struct BoundedBuilder {
    inner: TreeBuilder<Handle, RcDom>,
    exceeded: Cell<bool>,
}

impl TokenSink for BoundedBuilder {
    type Handle = Handle;

    fn process_token(&self, token: Token, line: u64) -> TokenSinkResult<Handle> {
        if self.exceeded.get() {
            return TokenSinkResult::Continue;
        }
        let result = self.inner.process_token(token, line);
        // Bound the stacks before passing another token to the tree builder. A lexical depth
        // check cannot do this reliably: HTML5 can ignore apparent closing or self-closing tags.
        let count = HandleCount::default();
        self.inner.trace_handles(&count);
        self.exceeded.set(count.0.get() > MAX_PARSER_HANDLES);
        result
    }

    fn end(&self) {
        self.inner.end();
    }

    fn adjusted_current_node_present_but_not_in_html_namespace(&self) -> bool {
        self.inner.adjusted_current_node_present_but_not_in_html_namespace()
    }
}

pub(super) fn parse(mut html: &str, fragment: bool) -> Result<RcDom> {
    let dom = RcDom::default();
    let mut opts = TokenizerOpts { discard_bom: false, ..Default::default() };
    let inner = if fragment {
        let context = create_element(&dom, QualName::new(None, ns!(html), local_name!("div")), vec![]);
        let builder = TreeBuilder::new_for_fragment(dom, context, None, Default::default());
        opts.initial_state = Some(builder.tokenizer_state_for_context_elem(false));
        builder
    } else {
        TreeBuilder::new(dom, Default::default())
    };
    let tokenizer = Tokenizer::new(BoundedBuilder { inner, exceeded: Cell::new(false) }, opts);
    let input = BufferQueue::default();
    html = html.strip_prefix('\u{feff}').unwrap_or(html);
    let too_large = || Error::Unsupported("linked page HTML nesting exceeds its limit".into());
    // On rejection, let the tokenizer finish at most this chunk without building any more tree.
    while !html.is_empty() {
        let (chunk, rest) = html.split_at(html.floor_char_boundary(CHUNK_BYTES.min(html.len())));
        html = rest;
        input.push_back(chunk.into());
        loop {
            let result = tokenizer.feed(&input);
            if tokenizer.sink.exceeded.get() {
                return Err(too_large());
            }
            if matches!(result, TokenizerResult::Done) {
                break;
            }
        }
    }
    tokenizer.end();
    if tokenizer.sink.exceeded.get() {
        return Err(too_large());
    }
    Ok(tokenizer.sink.inner.sink.finish())
}
