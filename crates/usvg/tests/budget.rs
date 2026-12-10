// Copyright 2026 the Resvg Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! `Options::budget`: what a conversion builds is charged, and past the budget it fails.

use std::sync::Arc;

use usvg::{Budget, Error, Options, Tree};

const HEAD: &str = "<svg xmlns='http://www.w3.org/2000/svg' \
    xmlns:xlink='http://www.w3.org/1999/xlink' width='20' height='20'>";

fn svg(body: &str) -> String {
    format!("{HEAD}{body}</svg>")
}

/// `levels` groups of ten `<use>` of the one before, from `#g0`: 10^levels copies of it.
fn use_chain(levels: usize, href: &str) -> String {
    let mut s = String::new();
    for i in 1..=levels {
        s += &format!("<g id='g{i}'>");
        for _ in 0..10 {
            s += &format!("<use {href}='#g{}'/>", i - 1);
        }
        s += "</g>";
    }
    s
}

fn parse(text: &str, budget: Option<Arc<Budget>>) -> Result<Tree, Error> {
    let opt = Options {
        budget,
        ..Options::default()
    };
    Tree::from_str(text, &opt)
}

fn budget() -> Arc<Budget> {
    Arc::new(Budget::new(50_000, 16 << 20))
}

fn over(text: &str) -> bool {
    let b = budget();
    let r = parse(text, Some(b.clone()));
    assert!(b.exceeded());
    matches!(r, Err(Error::ElementsLimitReached))
}

fn count(g: &usvg::Group) -> usize {
    g.children()
        .iter()
        .map(|n| {
            1 + match n {
                usvg::Node::Group(g) => count(g),
                _ => 0,
            }
        })
        .sum()
}

#[test]
fn a_small_document_is_charged_and_unchanged() {
    let text = svg(&format!(
        "<defs><rect id='g0' width='1' height='1'/>{}</defs><use href='#g2'/>",
        use_chain(2, "href")
    ));
    let plain = parse(&text, None).unwrap();
    let b = budget();
    let charged = parse(&text, Some(b.clone())).unwrap();
    assert_eq!(count(plain.root()), count(charged.root()));
    assert_eq!(b.nodes(), count(charged.root()) as u64);
    assert!(!b.exceeded());
    // About 100 rects and their groups: some KB held, more while parsing.
    assert!((10_000..1 << 20).contains(&b.bytes()), "{}", b.bytes());
    assert!(b.peak() >= b.bytes());
}

#[test]
fn use_expansion_hits_the_budget() {
    // 10^5 copies of a rect from 1.4 KB.
    let text = svg(&format!(
        "<defs><rect id='g0' width='1' height='1'/>{}</defs><use href='#g5'/>",
        use_chain(5, "href")
    ));
    assert!(over(&text));
}

#[test]
fn a_duplicate_id_is_resolved_as_usvg_does() {
    // The first `g0` is a rect, the second empty: a count keyed by the last id saw nothing.
    let text = svg(&format!(
        "<defs><rect id='g0' width='1' height='1'/><g id='g0'/>{}</defs><use href='#g5'/>",
        use_chain(5, "href")
    ));
    assert!(over(&text));
}

#[test]
fn two_hrefs_are_resolved_as_usvg_does() {
    // `href` wins over `xlink:href`, wherever it is: the chain follows `href`.
    let mut chain = String::new();
    for i in 1..=5 {
        chain += &format!("<g id='g{i}'>");
        for _ in 0..10 {
            chain += &format!("<use xlink:href='#e' href='#g{}'/>", i - 1);
        }
        chain += "</g>";
    }
    let text = svg(&format!(
        "<defs><rect id='g0' width='1' height='1'/><g id='e'/>{chain}</defs><use href='#g5'/>"
    ));
    assert!(over(&text));
}

#[test]
fn markers_per_vertex_hit_the_budget() {
    // 100 rects in a marker, drawn at each of 2000 vertices.
    let rects = "<rect width='1' height='1'/>".repeat(100);
    let points: String = (0..2000)
        .map(|i| format!("{} {} ", i % 20, i / 100))
        .collect();
    let text = svg(&format!(
        "<marker id='m' markerWidth='1' markerHeight='1'>{rects}</marker>\
         <polyline points='{points}' stroke='black' marker-mid='url(#m)'/>"
    ));
    assert!(over(&text));
}

#[test]
fn a_nested_svg_image_shares_the_budget() {
    let inner = svg(&format!(
        "<defs><rect id='g0' width='1' height='1'/>{}</defs><use href='#g5'/>",
        use_chain(5, "href")
    ));
    let href = format!("data:image/svg+xml;base64,{}", base64(inner.as_bytes()));
    let text = svg(&format!("<image width='9' height='9' href='{href}'/>"));
    assert!(over(&text));
    // Without a budget the nested image is parsed (and fails on usvg's own limit only).
    let small = svg("<rect width='1' height='1'/>");
    let href = format!("data:image/svg+xml;base64,{}", base64(small.as_bytes()));
    let text = svg(&format!("<image width='9' height='9' href='{href}'/>"));
    let b = budget();
    let tree = parse(&text, Some(b.clone())).unwrap();
    assert!(!b.exceeded());
    // The image's group and image, and the nested rect.
    assert_eq!(b.nodes(), count(tree.root()) as u64 + 1);
}

#[cfg(feature = "svgz")]
#[test]
fn a_nested_svgz_image_is_decompressed_within_the_budget() {
    use std::io::Write;
    let big = svg(&" ".repeat(4 << 20));
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(big.as_bytes()).unwrap();
    let gz = gz.finish().unwrap();
    let href = format!("data:image/svg+xml;base64,{}", base64(&gz));
    let text = svg(&format!("<image width='9' height='9' href='{href}'/>"));
    let b = Arc::new(Budget::new(50_000, 1 << 20));
    assert!(matches!(
        parse(&text, Some(b.clone())),
        Err(Error::ElementsLimitReached)
    ));
}

#[test]
fn a_nested_xml_tree_is_charged_before_it_is_parsed() {
    // roxmltree reserves a node per `<` and an attribute per `=`, even in a comment.
    let inner = svg(&format!("<!--{}-->", "=".repeat(1 << 20)));
    let href = format!("data:image/svg+xml;base64,{}", base64(inner.as_bytes()));
    let text = svg(&format!("<image width='9' height='9' href='{href}'/>"));
    assert!(over(&text));
}

#[test]
fn entities_are_charged_as_they_expand() {
    // 10 KB, referenced 100 times in an entity that is referenced 20 times: 20 MB of text.
    let a0 = "A".repeat(10_000);
    let a1 = "&a0;".repeat(100);
    let dtd = |decls: &str| format!("<!DOCTYPE svg [{decls}]>");
    let body = format!("{HEAD}<desc>{}</desc></svg>", "&a1;".repeat(20));
    let text = format!(
        "{}{body}",
        dtd(&format!("<!ENTITY a0 \"{a0}\"><!ENTITY a1 '{a1}'>"))
    );
    assert_eq!(Budget::xml_bytes(&text), u64::MAX);
    assert!(over(&text));
    // The first declaration wins in roxmltree: a later small one does not hide it.
    let text = format!(
        "{}{body}",
        dtd(&format!(
            "<!ENTITY a0 '{a0}'><!ENTITY a0 'x'><!ENTITY a1 '{a1}'>"
        ))
    );
    assert_eq!(Budget::xml_bytes(&text), u64::MAX);
    // Elements in entities: an entry each.
    let text = format!(
        "{}{HEAD}<defs>&b1;</defs></svg>",
        dtd(&format!(
            "<!ENTITY b0 '{}'><!ENTITY b1 '{}'>",
            "<g/>".repeat(100),
            "&b0;".repeat(100)
        ))
    );
    assert!(Budget::xml_bytes(&text) > 80 * 10_000);
    // A DTD that cannot be read is not bounded.
    assert_eq!(
        Budget::xml_bytes(&format!("<!DOCTYPE svg [<!ENTITY a0 'x>{HEAD}</svg>")),
        u64::MAX
    );
    // Illustrator's namespace entities: small, parsed.
    let text = format!(
        "{}<svg xmlns='&ns_svg;' width='20' height='20'><rect width='1' height='1'/></svg>",
        dtd(
            "<!ENTITY ns_svg \"http://www.w3.org/2000/svg\"><!ENTITY ns_flows \"http://ns.adobe.com/Flows/1.0/\">"
        )
    );
    assert!(Budget::xml_bytes(&text) < 4096);
    assert!(parse(&text, Some(budget())).is_ok());
}

#[test]
fn a_doctype_is_read_strictly() {
    let a0 = "A".repeat(10_000);
    let a1 = "&a0;".repeat(100);
    let body = format!("{HEAD}<desc>{}</desc></svg>", "&a1;".repeat(20));
    let decls = format!("<!ENTITY a0 '{a0}'><!ENTITY a1 '{a1}'>");
    // A DOCTYPE in a prolog comment or processing instruction is not the DOCTYPE.
    for prolog in [
        "<!-- <!DOCTYPE x> -->",
        "<?foo <!DOCTYPE x>?>",
        "<?xml version='1.0'?>\n",
    ] {
        let text = format!("{prolog}<!DOCTYPE svg [{decls}]>{body}");
        assert_eq!(Budget::xml_bytes(&text), u64::MAX, "{prolog}");
    }
    // Whitespace, an external id with `>[` in its literal.
    for head in ["<!DOCTYPE\nsvg [", "<!DOCTYPE svg SYSTEM \"x>[\" ["] {
        let text = format!("{head}{decls}]>{body}");
        assert_eq!(Budget::xml_bytes(&text), u64::MAX, "{head}");
    }
    // A redeclaration counts at the larger of the two.
    let text = format!("<!DOCTYPE svg [<!ENTITY a1 'x'>{decls}]>{body}");
    assert_eq!(Budget::xml_bytes(&text), u64::MAX);
    // Not read, so not bounded: a parameter entity reference, a second DOCTYPE.
    let pe = format!("<!DOCTYPE svg [<!ENTITY % p \"<!ENTITY a0 'x'>\"> %p;]>{HEAD}</svg>");
    assert_eq!(Budget::xml_bytes(&pe), u64::MAX);
    let second = format!("<!DOCTYPE svg []><!DOCTYPE svg []>{HEAD}</svg>");
    assert_eq!(Budget::xml_bytes(&second), u64::MAX);
    // A character reference for `&` in a value is a reference once expanded.
    for amp in ["&#38;", "&#x26;"] {
        let text = format!(
            "<!DOCTYPE svg [<!ENTITY a0 '{}'><!ENTITY a1 '{}'>]>{HEAD}<desc>{}</desc></svg>",
            "AA".repeat(5000),
            format!("{amp}a0;").repeat(100),
            "&a1;".repeat(100)
        );
        assert_eq!(Budget::xml_bytes(&text), u64::MAX, "{amp}");
    }
    // Character references in values may be markup: an entry each.
    let text = format!(
        "<!DOCTYPE svg [<!ENTITY b0 '{}'>]>{HEAD}<defs>{}</defs></svg>",
        "&#60;g/&#62;".repeat(100),
        "&b0;".repeat(100)
    );
    assert!(Budget::xml_bytes(&text) > 80 * 100 * 100);
}

#[test]
fn gradient_copies_per_node_stop_at_the_budget() {
    // An objectBoundingBox gradient of 4,000 stops on 4,000 nodes: a copy each (256 MB).
    let stops: String = (0..4000)
        .map(|i| {
            format!(
                "<stop offset='{}' stop-color='#{:06x}'/>",
                i as f64 / 4000.0,
                i * 977
            )
        })
        .collect();
    let text = svg(&format!(
        "<defs><radialGradient id='rg'>{stops}</radialGradient></defs>{}",
        "<rect width='9' height='9' fill='url(#rg)'/>".repeat(4000)
    ));
    let b = Arc::new(Budget::new(50_000, 16 << 20));
    assert!(matches!(
        parse(&text, Some(b.clone())),
        Err(Error::ElementsLimitReached)
    ));
    assert!(b.peak() < 24 << 20, "{}", b.peak());
}

fn base64(data: &[u8]) -> String {
    const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in data.chunks(3) {
        let n = u32::from(c[0]) << 16
            | u32::from(*c.get(1).unwrap_or(&0)) << 8
            | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..4 {
            out.push(if i <= c.len() {
                A[(n >> (18 - 6 * i) & 63) as usize] as char
            } else {
                '='
            });
        }
    }
    out
}
