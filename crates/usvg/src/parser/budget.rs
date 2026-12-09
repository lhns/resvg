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
    /// attribute per `=` before it starts (72 B each, measured on 64-bit), wherever they are.
    pub fn xml_bytes(text: &str) -> u64 {
        let marks = text.bytes().filter(|&b| b == b'<' || b == b'=').count() as u64;
        80u64
            .saturating_mul(marks)
            .saturating_add(text.len() as u64)
    }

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
        ImageKind::JPEG(d) | ImageKind::PNG(d) | ImageKind::GIF(d) | ImageKind::WEBP(d) => d.len(),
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
