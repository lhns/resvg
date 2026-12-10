// Copyright 2026 the Resvg Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! A limit on what one conversion builds (embedded-browser patch).

use std::mem::size_of;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use crate::{Group, Image, ImageKind, Node, Path, Text};

/// A limit on the nodes and heap one conversion builds, nested SVG images included.
///
/// Set [`Options::budget`](crate::Options::budget) to bound what a document can make usvg
/// build: `<use>` copies its target, markers copy their content per vertex, and an `<image>`
/// of SVG data is a whole document again, so a few KB of source can build far more than its
/// size. Every node usvg builds, and the parse tree it builds first, is charged here; past
/// either limit the conversion stops and fails with [`Error::ElementsLimitReached`].
///
/// Bytes are an estimate from the sizes of the nodes and what they own (path data, ids,
/// text), on the high side. After a conversion, [`Budget::bytes`] is what the tree holds
/// and [`Budget::peak`] the most it held at once, parse tree included.
///
/// [`Error::ElementsLimitReached`]: crate::Error::ElementsLimitReached
#[derive(Debug)]
pub struct Budget {
    max_nodes: u64,
    max_bytes: u64,
    nodes: AtomicU64,
    bytes: AtomicU64,
    peak: AtomicU64,
}

impl Budget {
    /// A budget of `max_nodes` tree nodes and `max_bytes` bytes.
    pub fn new(max_nodes: u64, max_bytes: u64) -> Self {
        Budget {
            max_nodes,
            max_bytes,
            nodes: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            peak: AtomicU64::new(0),
        }
    }

    /// Nodes charged so far.
    pub fn nodes(&self) -> u64 {
        self.nodes.load(Relaxed)
    }

    /// Bytes charged so far, less what was given back (parse trees that were dropped).
    pub fn bytes(&self) -> u64 {
        self.bytes.load(Relaxed)
    }

    /// The most bytes charged at once.
    pub fn peak(&self) -> u64 {
        self.peak.load(Relaxed)
    }

    /// Bytes that can still be charged.
    pub fn remaining_bytes(&self) -> u64 {
        if self.exceeded() {
            return 0;
        }
        self.max_bytes.saturating_sub(self.bytes())
    }

    /// Whether a limit was passed.
    pub fn exceeded(&self) -> bool {
        self.nodes() > self.max_nodes || self.peak() > self.max_bytes
    }

    /// Charges `nodes` and `bytes`; `false` once a limit is passed.
    pub fn charge(&self, nodes: u64, bytes: u64) -> bool {
        self.nodes.fetch_add(nodes, Relaxed);
        let now = self.bytes.fetch_add(bytes, Relaxed).saturating_add(bytes);
        self.peak.fetch_max(now, Relaxed);
        !self.exceeded()
    }

    /// Gives back `bytes` that are no longer held (charged with [`Budget::charge`]). The
    /// peak stays.
    pub fn refund(&self, bytes: u64) {
        let mut held = self.bytes.load(Relaxed);
        while let Err(now) =
            self.bytes
                .compare_exchange_weak(held, held.saturating_sub(bytes), Relaxed, Relaxed)
        {
            held = now;
        }
    }

    /// What roxmltree holds for `text` while it parses: it reserves a node per `<` and an
    /// attribute per `=` before it starts (72 B each, measured on 64-bit), wherever they are,
    /// and expands the DTD's entities where they are referenced (twice their length, and an
    /// entry per `<` and `=` in them). `u64::MAX` if the entities expand to more than
    /// [`Budget::MAX_ENTITY_BYTES`] or the DTD cannot be read.
    pub fn xml_bytes(text: &str) -> u64 {
        let raw = 80u64
            .saturating_mul(marks(text))
            .saturating_add(text.len() as u64);
        match entity_expansion(text) {
            Some((bytes, marks)) if bytes <= Self::MAX_ENTITY_BYTES => raw
                .saturating_add(2 * bytes)
                .saturating_add(80u64.saturating_mul(marks)),
            _ => u64::MAX,
        }
    }

    /// The most a document's entities may expand to, whatever the budget.
    pub const MAX_ENTITY_BYTES: u64 = 256 << 10;

    /// Charges one node, without its children (they are charged as they are added),
    /// but with a text's glyph paths. `false` once a limit is passed.
    pub fn charge_node(&self, node: &Node) -> bool {
        self.charge(1, node_bytes(node))
    }

    /// Charges a whole tree that was built elsewhere (a tree handed in by an image
    /// resolver, for one). `false` once a limit is passed.
    pub fn charge_tree(&self, group: &Group) -> bool {
        let (nodes, bytes) = tree_cost(group);
        self.charge(nodes, bytes)
    }
}

/// A node's slot in its parent's `Vec`, room to grow included.
const SLOT: u64 = 2 * size_of::<Node>() as u64;

/// Bytes a node holds itself: its box, what it owns, and a text's glyph paths.
fn node_bytes(node: &Node) -> u64 {
    SLOT + match node {
        Node::Group(g) => group_bytes(g),
        Node::Path(p) => path_bytes(p),
        Node::Image(i) => image_bytes(i),
        Node::Text(t) => text_bytes(t),
    }
}

/// Nodes and bytes of `group`'s children, recursively (the group itself excluded).
fn tree_cost(group: &Group) -> (u64, u64) {
    let mut nodes = 0u64;
    let mut bytes = 0u64;
    let mut stack = vec![group];
    while let Some(g) = stack.pop() {
        for child in &g.children {
            nodes += 1;
            bytes = bytes.saturating_add(node_bytes(child));
            match child {
                Node::Group(g) => stack.push(g),
                Node::Image(i) => {
                    if let ImageKind::SVG(tree) = &i.kind {
                        stack.push(&tree.root);
                    }
                }
                _ => {}
            }
        }
    }
    (nodes, bytes)
}

fn group_bytes(g: &Group) -> u64 {
    // The group's box, its bounding boxes (computed after parsing), its id and filters.
    (size_of::<Group>() + 64 + g.id.len() + 8 * g.filters.len()) as u64
}

pub(crate) fn path_bytes(p: &Path) -> u64 {
    let data = &p.data;
    let dash = p
        .stroke
        .as_ref()
        .and_then(|s| s.dasharray.as_ref())
        .map_or(0, |d| 4 * d.len());
    // The box, its bounding boxes, and the path data (shared with other copies, charged
    // for each, as a copy usually does not share it), at twice its length: the builder
    // leaves its vectors up to twice as large.
    (size_of::<Path>()
        + 64
        + p.id.len()
        + dash
        + 64
        + 16 * data.points().len()
        + 2 * data.verbs().len()) as u64
}

fn image_bytes(i: &Image) -> u64 {
    let data = match &i.kind {
        // The encoded data, and its pixels at 8 B each: decoded at every paint (resvg and
        // anyrender_svg), bitmap emoji glyphs (CBDT, sbix) included.
        ImageKind::JPEG(d) | ImageKind::PNG(d) | ImageKind::GIF(d) | ImageKind::WEBP(d) => {
            let px = imagesize::blob_size(d).map_or(0, |s| s.width.saturating_mul(s.height));
            d.len().saturating_add(px.saturating_mul(8))
        }
        // Charged as it is built (data) or by the resolver that handed it in.
        ImageKind::SVG(_) => size_of::<crate::Tree>(),
    };
    (size_of::<Image>() + i.id.len() + data) as u64
}

fn text_bytes(t: &Text) -> u64 {
    let mut bytes = size_of::<Text>() + t.id.len() + 4 * (t.dx.len() + t.dy.len() + t.rotate.len());
    for chunk in &t.chunks {
        bytes += size_of::<crate::TextChunk>() + chunk.text.len();
        for span in &chunk.spans {
            bytes += size_of::<crate::TextSpan>()
                + 16 * span.font.families.len()
                + 32
                + 8 * span.baseline_shift.len();
        }
    }
    #[cfg(feature = "text")]
    for span in &t.layouted {
        bytes += size_of::<crate::text::layout::Span>()
            + span.positioned_glyphs.len() * size_of::<crate::text::layout::PositionedGlyph>();
        for glyph in &span.positioned_glyphs {
            bytes += glyph.text.len();
        }
        for p in [&span.overline, &span.underline, &span.line_through]
            .into_iter()
            .flatten()
        {
            bytes += path_bytes(p) as usize;
        }
    }
    let (_, glyphs) = tree_cost(&t.flattened);
    (bytes + size_of::<Group>()) as u64 + glyphs
}

/// `<` and `=` in `s`: what roxmltree reserves an entry for.
fn marks(s: &str) -> u64 {
    s.bytes().filter(|&b| b == b'<' || b == b'=').count() as u64
}

/// Bytes and marks the entity references of `text` expand to, as roxmltree expands them:
/// parameter entities count as general ones, external ones are empty, references nest at most
/// 10 deep. Conservative where readers could differ: of two declarations of a name, the larger;
/// each character reference in a value is an entry (it may be a `<` or `=`). `None` (not
/// bounded) for a DOCTYPE this strict scan cannot read fully, a parameter entity reference in
/// the internal subset, or a second DOCTYPE.
fn entity_expansion(text: &str) -> Option<(u64, u64)> {
    let b = text.as_bytes();
    // The prolog: byte order mark, whitespace, processing instructions (the XML declaration
    // among them) and comments. A DOCTYPE inside one of them is not one.
    let mut i = if text.starts_with('\u{feff}') { 3 } else { 0 };
    loop {
        while b.get(i).is_some_and(u8::is_ascii_whitespace) {
            i += 1;
        }
        let rest = &text[i..];
        if let Some(r) = rest.strip_prefix("<?") {
            i += 2 + r.find("?>")? + 2;
        } else if let Some(r) = rest.strip_prefix("<!--") {
            i += 4 + r.find("-->")? + 3;
        } else if rest.starts_with("<!DOCTYPE") {
            break;
        } else {
            // No DOCTYPE: roxmltree refuses one after the root element starts.
            return Some((0, 0));
        }
    }
    i += 9;
    // `<!DOCTYPE` S Name (S ExternalID)? S? ('[' intSubset ']' S?)? '>'
    let spaces = |i: &mut usize| {
        let start = *i;
        while b.get(*i).is_some_and(u8::is_ascii_whitespace) {
            *i += 1;
        }
        *i > start
    };
    let quoted = |i: &mut usize| -> Option<()> {
        let q = *b.get(*i)?;
        if q != b'"' && q != b'\'' {
            return None;
        }
        *i += 1 + text[*i + 1..].find(q as char)? + 1;
        Some(())
    };
    if !spaces(&mut i) {
        return None;
    }
    while b
        .get(i)
        .is_some_and(|c| !c.is_ascii_whitespace() && *c != b'[' && *c != b'>')
    {
        i += 1;
    }
    spaces(&mut i);
    if text[i..].starts_with("SYSTEM") {
        i += 6;
        spaces(&mut i).then_some(())?;
        quoted(&mut i)?;
    } else if text[i..].starts_with("PUBLIC") {
        i += 6;
        spaces(&mut i).then_some(())?;
        quoted(&mut i)?;
        spaces(&mut i).then_some(())?;
        quoted(&mut i)?;
    }
    spaces(&mut i);
    let mut entities: std::collections::HashMap<&str, Vec<String>> =
        std::collections::HashMap::new();
    match *b.get(i)? {
        b'>' => i += 1,
        b'[' => {
            i += 1;
            loop {
                spaces(&mut i);
                let rest = &text[i..];
                if rest.starts_with(']') {
                    i += 1;
                    spaces(&mut i);
                    (*b.get(i)? == b'>').then_some(())?;
                    i += 1;
                    break;
                } else if let Some(comment) = rest.strip_prefix("<!--") {
                    i += 4 + comment.find("-->")? + 3;
                } else if rest.starts_with("<?") {
                    i += rest.find("?>")? + 2;
                } else if rest.starts_with("<!ENTITY") {
                    i += 8;
                    spaces(&mut i).then_some(())?;
                    if b.get(i) == Some(&b'%') {
                        i += 1;
                        spaces(&mut i).then_some(())?;
                    }
                    let name_start = i;
                    while b.get(i).is_some_and(|c| !c.is_ascii_whitespace()) {
                        i += 1;
                    }
                    let name = &text[name_start..i];
                    spaces(&mut i).then_some(())?;
                    let value =
                        if text[i..].starts_with("SYSTEM") || text[i..].starts_with("PUBLIC") {
                            // An external entity: nothing without a resolver.
                            i += skip_decl(&text[i..])? - 1;
                            ""
                        } else {
                            let start = i + 1;
                            quoted(&mut i)?;
                            &text[start..i - 1]
                        };
                    spaces(&mut i);
                    (*b.get(i)? == b'>').then_some(())?;
                    i += 1;
                    // Character references are replaced when the entity is declared: `&#38;`
                    // in a value is a reference once it is expanded.
                    entities
                        .entry(name)
                        .or_default()
                        .push(decode_char_refs(value));
                } else if rest.starts_with("<!ELEMENT")
                    || rest.starts_with("<!ATTLIST")
                    || rest.starts_with("<!NOTATION")
                {
                    i += skip_decl(rest)?;
                } else {
                    // A parameter entity reference, or anything else: not read.
                    return None;
                }
            }
        }
        _ => return None,
    }
    let body = &text[i..];
    if body.contains("<!DOCTYPE") {
        return None;
    }
    let mut memo = std::collections::HashMap::new();
    let (mut bytes, mut count) = (0u64, 0u64);
    for name in references(body) {
        if entities.contains_key(name) {
            let (b, m) = expand(name, &entities, &mut memo, 0)?;
            bytes = bytes.saturating_add(b);
            count = count.saturating_add(m);
        }
    }
    Some((bytes, count))
}

/// Past a markup declaration (to its `>`, over quoted literals).
fn skip_decl(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    let mut i = 0;
    loop {
        match *b.get(i)? {
            b'>' => return Some(i + 1),
            q @ (b'"' | b'\'') => i += 1 + s[i + 1..].find(q as char)?,
            _ => {}
        }
        i += 1;
    }
}

/// The names of the entity references `&name;` in `s` (character references left out).
fn references(s: &str) -> impl Iterator<Item = &str> {
    s.split('&').skip(1).filter_map(|r| {
        let name = &r[..r.find(';')?];
        (!name.is_empty()
            && !name.starts_with('#')
            && !name.contains(|c: char| c.is_whitespace() || c == '<' || c == '&'))
        .then_some(name)
    })
}

/// Bytes and marks entity `name` expands to (the larger of its declarations); `None` past
/// roxmltree's depth.
fn expand<'a>(
    name: &'a str,
    entities: &'a std::collections::HashMap<&'a str, Vec<String>>,
    memo: &mut std::collections::HashMap<&'a str, (u64, u64)>,
    depth: u32,
) -> Option<(u64, u64)> {
    if let Some(&r) = memo.get(name) {
        return Some(r);
    }
    if depth > 10 {
        return None;
    }
    let mut largest = (0u64, 0u64);
    for value in &entities[name] {
        let (mut bytes, mut count) = (value.len() as u64, marks(value));
        for r in references(value) {
            if entities.contains_key(r) {
                let (b, m) = expand(r, entities, memo, depth + 1)?;
                bytes = bytes.saturating_add(b);
                count = count.saturating_add(m);
            }
        }
        largest = (largest.0.max(bytes), largest.1.max(count));
    }
    memo.insert(name, largest);
    Some(largest)
}

/// `value` with its character references (`&#38;`, `&#x26;`) replaced, as when an entity is
/// declared. One that does not decode is kept, and counted as a mark.
fn decode_char_refs(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(i) = rest.find("&#") {
        out.push_str(&rest[..i]);
        let after = &rest[i + 2..];
        let decoded = after.find(';').and_then(|end| {
            let digits = &after[..end];
            let code = match digits.strip_prefix(['x', 'X']) {
                Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                None => digits.parse().ok()?,
            };
            Some((char::from_u32(code)?, end + 1))
        });
        match decoded {
            Some((c, len)) => {
                out.push(c);
                rest = &after[len..];
            }
            None => {
                // Not a character reference: kept as `<` would be (an entry).
                out.push('<');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}
