//! HTML → title, readable text and outgoing links.

use scraper::{ElementRef, Html, Node, Selector};
use url::Url;

pub struct Extracted {
    pub title: String,
    pub text: String,
    pub links: Vec<Url>,
    /// `<meta name="robots" content="noindex">`.
    pub noindex: bool,
    /// `<meta name="robots" content="nofollow">`.
    pub nofollow: bool,
}

/// Elements whose text is never page content.
const SKIP: &[&str] = &["script", "style", "noscript", "template", "svg", "nav", "footer", "header", "aside", "form", "button", "select", "iframe"];
/// Elements that end a line of text.
const BLOCK: &[&str] = &["p", "div", "br", "li", "tr", "h1", "h2", "h3", "h4", "h5", "h6", "pre", "blockquote", "section", "article", "table", "dd", "dt"];

pub fn extract(html: &str, base: &Url) -> Extracted {
    let doc = Html::parse_document(html);
    let sel = |s| Selector::parse(s).unwrap();

    let mut title = doc.select(&sel("title")).next().map(|t| t.text().collect::<String>()).unwrap_or_default();
    if title.trim().is_empty() {
        title = doc.select(&sel("h1")).next().map(|t| t.text().collect::<String>()).unwrap_or_default();
    }
    let title = title.split_whitespace().collect::<Vec<_>>().join(" ");

    let mut noindex = false;
    let mut nofollow = false;
    for m in doc.select(&sel("meta[name]")) {
        if m.value().attr("name").is_some_and(|n| n.eq_ignore_ascii_case("robots")) {
            let c = m.value().attr("content").unwrap_or_default().to_ascii_lowercase();
            noindex |= c.contains("noindex") || c.contains("none");
            nofollow |= c.contains("nofollow") || c.contains("none");
        }
    }

    // Prefer <main>/<article> when present: less boilerplate.
    let root = doc
        .select(&sel("main"))
        .next()
        .or_else(|| doc.select(&sel("article")).next())
        .or_else(|| doc.select(&sel("body")).next())
        .unwrap_or_else(|| doc.root_element());
    let mut text = String::new();
    walk(root, &mut text);
    let text = text
        .lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n");

    let base = doc
        .select(&sel("base[href]"))
        .next()
        .and_then(|b| b.value().attr("href"))
        .and_then(|h| base.join(h).ok())
        .unwrap_or_else(|| base.clone());
    let mut links = Vec::new();
    for a in doc.select(&sel("a[href]")) {
        if a.value().attr("rel").is_some_and(|r| r.contains("nofollow")) {
            continue;
        }
        if let Some(mut u) = a.value().attr("href").and_then(|h| base.join(h.trim()).ok()) {
            if matches!(u.scheme(), "http" | "https") {
                u.set_fragment(None);
                links.push(u);
            }
        }
    }
    Extracted { title, text, links, noindex, nofollow }
}

fn walk(el: ElementRef, out: &mut String) {
    for child in el.children() {
        match child.value() {
            Node::Text(t) => out.push_str(t),
            Node::Element(e) => {
                let name = e.name();
                if SKIP.contains(&name) {
                    continue;
                }
                if let Some(c) = ElementRef::wrap(child) {
                    walk(c, out);
                }
                if BLOCK.contains(&name) {
                    out.push('\n');
                } else {
                    out.push(' ');
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_text_and_links() {
        let html = r#"<html><head><title> Hello
            World </title><script>var x = "nope";</script></head>
            <body><nav><a href="/nav">Nav</a></nav>
            <p>First <b>para</b>.</p><p>Second</p>
            <a href="b.html#frag">B</a> <a href="mailto:x@y">mail</a>
            <a href="https://other.org/" rel="nofollow">nf</a></body></html>"#;
        let e = extract(html, &Url::parse("https://ex.com/dir/a.html").unwrap());
        assert_eq!(e.title, "Hello World");
        assert!(e.text.contains("First para ."));
        assert!(!e.text.contains("nope") && !e.text.contains("Nav"));
        let links: Vec<_> = e.links.iter().map(|u| u.as_str()).collect();
        // Nav links are not text, but they are still followed.
        assert_eq!(links, ["https://ex.com/nav", "https://ex.com/dir/b.html"]);
    }
}
