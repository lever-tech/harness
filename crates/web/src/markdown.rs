//! CommonMark to a small DOM vocabulary. This never generates HTML.
use crate::abi::ANSWER_MOST;
use pulldown_cmark::{Alignment, CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use serde::Serialize;

pub(crate) const INPUT_MOST: usize = 256 * 1024;
const TOKENS_MOST: usize = 4096;
const STACK_MOST: usize = 48;

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum Token {
    End([&'static str; 1]),
    Node([&'static str; 2]),
    Text((&'static str, String)),
    Attribute((&'static str, &'static str, String)),
}

#[derive(Default)]
struct Projection {
    tokens: Vec<Token>,
    stack: Vec<u8>,
    depth: usize,
    head: bool,
    alignment: Vec<Alignment>,
    column: usize,
    // Even a reference link used many times cannot multiply a URL past this bound.
    budget: usize,
}

impl Projection {
    fn push(&mut self, token: Token) -> Option<()> {
        let escaped = match &token {
            Token::Text((_, value)) | Token::Attribute((_, _, value)) => value.len() * 6,
            _ => 0,
        };

        self.budget += 32 + escaped;
        if self.tokens.len() == TOKENS_MOST || self.budget >= ANSWER_MOST {
            return None;
        }

        self.tokens.push(token);
        Some(())
    }

    fn start(&mut self, tag: Tag<'_>) -> Option<()> {
        let mut attribute = None;
        let nodes: &[&str] = match tag {
            Tag::Paragraph => &["p"],
            Tag::Heading { level, .. } => match level {
                pulldown_cmark::HeadingLevel::H1 => &["h1"],
                pulldown_cmark::HeadingLevel::H2 => &["h2"],
                pulldown_cmark::HeadingLevel::H3 => &["h3"],
                pulldown_cmark::HeadingLevel::H4 => &["h4"],
                pulldown_cmark::HeadingLevel::H5 => &["h5"],
                pulldown_cmark::HeadingLevel::H6 => &["h6"],
            },
            Tag::BlockQuote(_) => &["blockquote"],
            Tag::CodeBlock(kind) => {
                if let CodeBlockKind::Fenced(info) = kind {
                    let lang: String = info
                        .split(|c: char| c.is_whitespace() || c == ',')
                        .next()
                        .unwrap_or("")
                        .chars()
                        .filter(|c| {
                            c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.' | '_' | '#')
                        })
                        .take(32)
                        .collect();

                    if !lang.is_empty() {
                        attribute = Some(lang);
                    }
                }
                &["pre", "code"]
            }
            Tag::List(None) => &["ul"],
            Tag::List(Some(start)) => {
                if start != 1 {
                    attribute = Some(start.to_string());
                }
                &["ol"]
            }
            Tag::Item => &["li"],
            Tag::Emphasis => &["em"],
            Tag::Strong => &["strong"],
            Tag::Strikethrough => &["del"],
            Tag::Table(alignment) => {
                self.alignment = alignment;
                &["table"]
            }
            Tag::TableHead => {
                self.head = true;
                self.column = 0;
                &["thead", "tr"]
            }
            Tag::TableRow => {
                self.column = 0;
                &["tr"]
            }
            Tag::TableCell => {
                attribute = match self.alignment.get(self.column) {
                    Some(Alignment::Left) => Some("left"),
                    Some(Alignment::Center) => Some("center"),
                    Some(Alignment::Right) => Some("right"),
                    _ => None,
                }
                .map(str::to_owned);
                self.column += 1;
                if self.head { &["th"] } else { &["td"] }
            }
            Tag::Link { dest_url, .. } => {
                attribute = Some(dest_url.into_string());
                &["a"]
            }
            Tag::Image { .. } => &["span"],
            _ => &[],
        };

        self.depth += nodes.len();
        if self.depth > STACK_MOST || self.stack.len() == STACK_MOST {
            return None;
        }

        self.stack.push(nodes.len() as u8);
        for &node in nodes {
            self.push(match attribute.take() {
                Some(value) => Token::Attribute(("+", node, value)),
                None => Token::Node(["+", node]),
            })?;
        }
        Some(())
    }

    fn end(&mut self, tag: TagEnd) -> Option<()> {
        if tag == TagEnd::TableHead {
            self.head = false;
        }

        for _ in 0..self.stack.pop()? {
            self.depth -= 1;
            self.push(Token::End(["-"]))?;
        }
        Some(())
    }

    fn event(&mut self, event: Event<'_>) -> Option<()> {
        let token = match event {
            Event::Start(tag) => return self.start(tag),
            Event::End(tag) => return self.end(tag),
            Event::Text(text) | Event::Html(text) | Event::InlineHtml(text) => {
                Token::Text(("t", text.into_string()))
            }
            Event::Code(text) => {
                if self.depth == STACK_MOST {
                    return None;
                }
                self.push(Token::Node(["+", "code"]))?;
                self.push(Token::Text(("t", text.into_string())))?;
                Token::End(["-"])
            }
            Event::SoftBreak => Token::Text(("t", "\n".into())),
            Event::HardBreak => Token::Node(["v", "br"]),
            Event::Rule => Token::Node(["v", "hr"]),
            Event::TaskListMarker(done) => {
                Token::Text(("t", if done { "[x] " } else { "[ ] " }.into()))
            }
            _ => return Some(()),
        };

        self.push(token)
    }
}

/// An empty or refused projection falls back to the source text in the page.
pub(crate) fn project(input: &[u8]) -> Option<Vec<u8>> {
    if input.is_empty() || input.len() > INPUT_MOST {
        return None;
    }

    let text = std::str::from_utf8(input).ok()?;
    let mut projection = Projection::default();
    let options =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;

    for event in Parser::new_ext(text, options) {
        projection.event(event)?;
    }

    if !projection.stack.is_empty() {
        return None;
    }

    serde_json::to_vec(&projection.tokens).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn the_projection_is_structural_and_has_no_image_or_html_instruction() {
        let source = b"## Heading\n\n7. **first**\n\n| a | b |\n| - | - |\n| c | d |\n\n![alt](https://example.invalid/x)\n\n<div>literal</div>\n";
        let output: Vec<Value> = serde_json::from_slice(&project(source).unwrap()).unwrap();

        for token in [
            json!(["+", "h2"]),
            json!(["+", "ol", "7"]),
            json!(["+", "strong"]),
            json!(["+", "thead"]),
            json!(["+", "th"]),
            json!(["+", "td"]),
            json!(["+", "span"]),
            json!(["t", "alt"]),
            json!(["t", "<div>literal</div>\n"]),
        ] {
            assert!(output.contains(&token), "missing {token}");
        }
        assert!(
            !output
                .iter()
                .any(|token| token.to_string().contains("example.invalid"))
        );
    }

    #[test]
    fn the_terminal_and_browser_keep_the_same_heading_table_code_and_link() {
        use lh_front::{
            line::{RowKind, Style},
            markdown::Blocks,
        };

        let source = "## Heading\n\n| Name |\n| --- |\n| First |\n\n```sh\necho hello\n```\n\n[Docs](https://example.invalid/docs)";
        let mut parser = Blocks::default();
        let mut rows = Vec::new();
        for line in source.lines() {
            rows.extend(parser.push(line, Style::Text).unwrap());
        }
        rows.extend(parser.flush());

        let tokens: Vec<Value> =
            serde_json::from_slice(&project(source.as_bytes()).unwrap()).unwrap();
        assert!(
            rows.iter()
                .any(|row| matches!(row.kind, RowKind::Heading { level: 2 })
                    && row.line.text() == "## Heading")
        );
        assert!(tokens.contains(&json!(["+", "h2"])));
        assert!(tokens.contains(&json!(["t", "Heading"])));
        assert!(rows.iter().any(|row| matches!(&row.kind, RowKind::Table { header: false, cells } if cells[0].line.text() == "First")));
        assert!(tokens.contains(&json!(["+", "td"])));
        assert!(tokens.contains(&json!(["t", "First"])));
        assert!(
            rows.iter().any(
                |row| matches!(row.kind, RowKind::FenceBody) && row.line.text() == "echo hello"
            )
        );
        assert!(tokens.contains(&json!(["+", "pre", "sh"])));
        assert!(tokens.contains(&json!(["t", "echo hello\n"])));
        assert!(rows.iter().any(|row| {
            row.links
                .iter()
                .any(|link| link.href == "https://example.invalid/docs")
                && row.line.text().contains("Docs")
        }));
        assert!(tokens.contains(&json!(["+", "a", "https://example.invalid/docs"])));
        assert!(tokens.contains(&json!(["t", "Docs"])));
    }

    #[test]
    fn bytes_and_encoding_are_bounded() {
        assert!(project(&vec![b'x'; INPUT_MOST]).is_some());
        assert!(project(&vec![b'x'; INPUT_MOST + 1]).is_none());
        assert!(project(&[255]).is_none());
        assert!(project(&[]).is_none());
    }

    #[test]
    fn tokens_and_depth_stop_at_their_bounds() {
        let mut tokens = Projection::default();
        for _ in 0..TOKENS_MOST {
            assert!(tokens.event(Event::Rule).is_some());
        }
        assert!(tokens.event(Event::Rule).is_none());

        let mut depth = Projection::default();
        for _ in 0..STACK_MOST {
            assert!(depth.start(Tag::Paragraph).is_some());
        }
        assert!(depth.start(Tag::Paragraph).is_none());
    }

    #[test]
    fn frame_budget_admits_a_link_target_only_as_many_times_as_it_fits() {
        let target = format!("https://example.invalid/{}", "x".repeat(8000));
        let charge = 32 + target.len() * 6;
        let mut projection = Projection::default();

        for _ in 0..(ANSWER_MOST - 1) / charge {
            assert!(
                projection
                    .push(Token::Attribute(("+", "a", target.clone())))
                    .is_some()
            );
        }
        assert!(
            projection
                .push(Token::Attribute(("+", "a", target)))
                .is_none()
        );
    }

    #[test]
    fn fenced_code_language_tags_are_emitted_sanitized_and_bounded() {
        let source = format!(
            "```rust,no_run\nfn a() {{}}\n```\n\n```\nplain\n```\n\n```{}\nlong\n```\n",
            "x".repeat(64)
        );
        let tokens: Vec<Value> =
            serde_json::from_slice(&project(source.as_bytes()).unwrap()).unwrap();

        assert!(tokens.contains(&json!(["+", "pre", "rust"])));
        assert!(tokens.contains(&json!(["+", "pre"])));
        assert!(tokens.contains(&json!(["+", "pre", "x".repeat(32)])));
    }
}
