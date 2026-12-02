use pulldown_cmark::{CowStr, Event, HeadingLevel, LinkType, Parser, Tag as MdTag};
use zgui_static_render::{StaticNode, Tag};

/// Styles a naturally sized document whose width follows the viewport.
pub(super) const CSS: &str = r#"
.md-page {
    display: block;
    width: 100%;
    padding: 32px 5% 56px;
    background: #f8f7f3;
    color: #222b2a;
    font: 16px/1.65 "Noto Sans", "Noto Sans CJK SC", sans-serif;
    white-space: pre-line;
    overflow-wrap: anywhere;
    user-select: text;
}
.md-content { max-width: 720px; margin: 0 auto; }
.md-paragraph, .md-h1, .md-h2, .md-h3, .md-h4, .md-h5, .md-h6 {
    display: block;
    margin: 0 0 16px;
}
.md-h1, .md-h2, .md-h3, .md-h4, .md-h5, .md-h6 {
    color: #153d37;
    font-weight: 700;
    line-height: 1.25;
}
.md-h1 { font-size: 34px; }
.md-h2 { font-size: 24px; margin-top: 28px; }
.md-h3 { font-size: 20px; margin-top: 24px; }
.md-h4 { font-size: 18px; margin-top: 20px; }
.md-h5 { font-size: 16px; margin-top: 20px; }
.md-h6 { font-size: 15px; margin-top: 20px; color: #4b5a57; }
.md-quote {
    margin: 0 0 16px;
    padding: 12px 16px;
    border-left: 3px solid #419184;
    background: #eaf1ed;
}
.md-list { margin: 0 0 16px; }
.md-item {
    display: grid;
    grid-template-columns: max-content minmax(0, 1fr);
    gap: 8px;
    margin: 0 0 4px;
}
.md-marker { color: #326a60; user-select: none; }
.md-item-body > .md-list { margin-top: 4px; }
.md-quote > :last-child, .md-item-body > :last-child { margin-bottom: 0; }
.md-code, .md-inline-code {
    font-family: monospace, "Noto Sans", "Noto Sans CJK SC";
    white-space: pre-wrap;
}
.md-code {
    display: block;
    font-size: 14px;
    margin: 0 0 16px;
    padding: 12px 16px;
    border: 1px solid #deded5;
    border-radius: 5px;
    background: #efeee7;
}
.md-inline-code { color: #874719; }
.md-emphasis, .md-image-alt { font-style: italic; }
.md-strong { font-weight: 700; }
.md-link { color: #125d51; text-decoration: underline; }
.md-link-target, .md-image-alt { color: #4b5a57; }
.md-rule { height: 1px; margin: 20px 0; background: #ccd4cd; }
"#;

/// Lowers CommonMark into selectable read-only text and boxes; input never becomes markup or assets.
pub(super) fn document(source: &str) -> StaticNode {
    let mut builder = Builder::default();
    builder.open(Tag::Box, "md-content", Close::Plain);
    for event in Parser::new(source) {
        match event {
            Event::Start(tag) => builder.start(tag),
            Event::End(_) => builder.end(),
            Event::Text(text) | Event::Html(text) => builder.text(&text),
            Event::Code(text) | Event::InlineHtml(text) => {
                builder.push_text("md-inline-code", text.into());
            }
            Event::SoftBreak => builder.text(" "),
            Event::HardBreak => builder.text("\n"),
            Event::Rule => {
                let rule = builder.node(Tag::Box, "md-rule");
                builder.current().node.children.push(rule);
            }
            // Parser::new enables only CommonMark, not extended math, footnotes or task markers.
            _ => {}
        }
    }

    let mut page = StaticNode::new("page", Tag::Box);
    page.classes.push("md-page".into());
    page.children.push(builder.pop().node);
    page
}

#[derive(Default)]
struct Builder<'a> {
    next_key: usize,
    open: Vec<Frame<'a>>,
}

struct Frame<'a> {
    node: StaticNode,
    close: Close<'a>,
}

enum Close<'a> {
    Plain,
    List(Option<u64>),
    Item(String),
    Link(CowStr<'a>),
    Image,
}

impl<'a> Builder<'a> {
    fn start(&mut self, tag: MdTag<'a>) {
        let (element, class, close) = match tag {
            MdTag::Paragraph => (Tag::Text, "md-paragraph", Close::Plain),
            MdTag::Heading { level, .. } => {
                let class = match level {
                    HeadingLevel::H1 => "md-h1",
                    HeadingLevel::H2 => "md-h2",
                    HeadingLevel::H3 => "md-h3",
                    HeadingLevel::H4 => "md-h4",
                    HeadingLevel::H5 => "md-h5",
                    HeadingLevel::H6 => "md-h6",
                };
                (Tag::Text, class, Close::Plain)
            }
            MdTag::BlockQuote(_) => (Tag::Box, "md-quote", Close::Plain),
            MdTag::CodeBlock(_) | MdTag::HtmlBlock => (Tag::Text, "md-code", Close::Plain),
            MdTag::List(first) => (Tag::Box, "md-list", Close::List(first)),
            MdTag::Item => {
                let marker = match &mut self.current().close {
                    Close::List(Some(next)) => {
                        let marker = format!("{next}.");
                        *next += 1;
                        marker
                    }
                    _ => "•".into(),
                };
                (Tag::Box, "md-item-body", Close::Item(marker))
            }
            MdTag::Emphasis => (Tag::Text, "md-emphasis", Close::Plain),
            MdTag::Strong => (Tag::Text, "md-strong", Close::Plain),
            MdTag::Link {
                link_type,
                dest_url,
                ..
            } => {
                let close = if matches!(link_type, LinkType::Autolink | LinkType::Email) {
                    Close::Plain // The autolink label already displays the address.
                } else {
                    Close::Link(dest_url)
                };
                (Tag::Text, "md-link", close)
            }
            MdTag::Image { .. } => (Tag::Text, "md-image-alt", Close::Image),
            _ => (Tag::Box, "", Close::Plain),
        };
        self.open(element, class, close);
    }

    fn end(&mut self) {
        let Frame { mut node, close } = self.pop();
        let mut link_target = None;
        match close {
            Close::Item(marker) => {
                let mut label = self.node(Tag::Text, "md-marker");
                label.text = Some(marker);
                let mut item = self.node(Tag::Box, "md-item");
                item.children = vec![label, node];
                node = item;
            }
            Close::Link(destination) if !destination.is_empty() => {
                if node.text.is_none() && node.children.is_empty() {
                    node.text = Some(destination.into());
                } else {
                    link_target = Some(destination);
                }
            }
            Close::Image if node.text.is_none() && node.children.is_empty() => {
                node.text = Some("[Image]".into());
            }
            _ => {}
        }
        self.current().node.children.push(node);
        if let Some(destination) = link_target {
            self.push_text("md-link-target", format!(" ({destination})"));
        }
    }

    fn open(&mut self, tag: Tag, class: &str, close: Close<'a>) {
        let node = self.node(tag, class);
        self.open.push(Frame { node, close });
    }

    fn current(&mut self) -> &mut Frame<'a> {
        self.open
            .last_mut()
            .expect("document content frame is open")
    }

    fn pop(&mut self) -> Frame<'a> {
        self.open.pop().expect("CommonMark events are balanced")
    }

    fn node(&mut self, tag: Tag, class: &str) -> StaticNode {
        let mut node = StaticNode::new(format!("md-{}", self.next_key), tag);
        self.next_key += 1;
        if !class.is_empty() {
            node.classes.push(class.into());
        }
        node
    }

    fn text(&mut self, text: &str) {
        let parent = &mut self.current().node;
        // StaticNode renders its own text before its children; keep subsequent runs in order.
        match parent.children.last_mut() {
            None => parent.text.get_or_insert_with(String::new).push_str(text),
            Some(child) if child.tag == Tag::Text && child.classes.is_empty() => {
                child.text.get_or_insert_with(String::new).push_str(text);
            }
            Some(_) => self.push_text("", text.into()),
        }
    }

    fn push_text(&mut self, class: &str, text: String) {
        let mut node = self.node(Tag::Text, class);
        node.text = Some(text);
        self.current().node.children.push(node);
    }
}

#[cfg(test)]
mod tests {
    use zgui_static_render::{Extent, LogicalPoint, PrepareOptions, PreparedLayout, ResourceSet};

    use super::{CSS, document};

    #[test]
    fn copies_inline_styles_as_text_across_paragraphs() {
        let root = document("First **line**.\n\nThe second `paragraph` is longer.");
        let paragraphs = &root.children[0].children;
        let first = paragraphs[0].key.clone();
        let second = paragraphs[1].key.clone();
        let mut options = PrepareOptions::new(Extent {
            width: 420.0,
            height: 190.0,
        });
        options.stylesheets.push(CSS.into());
        let resources = ResourceSet::load(Default::default()).unwrap();
        let layout = PreparedLayout::prepare(root, options, &resources).unwrap();
        let first = layout.metrics(&first).unwrap().border_box;
        let second = layout.metrics(&second).unwrap().border_box;
        let start = LogicalPoint {
            x: first.x + 0.5,
            y: first.y + first.height / 2.0,
        };
        let end = LogicalPoint {
            x: second.x + second.width - 1.0,
            y: second.y + second.height / 2.0,
        };
        let selection = layout.select_text("page", start, end).unwrap().unwrap();
        assert_eq!(
            selection.text(),
            "First line.\nThe second paragraph is longer."
        );
    }

    #[test]
    fn paragraph_hit_selects_wrapped_inline_runs_without_neighbors() {
        let root = document(
            "Before.\n\nFirst **bold** words and `inline code` followed by the rest of this paragraph.\n\nAfter.",
        );
        let key = root.children[0].children[1].key.clone();
        let mut options = PrepareOptions::new(Extent {
            width: 200.0,
            height: 500.0,
        });
        options.stylesheets.push(CSS.into());
        let resources = ResourceSet::load(Default::default()).unwrap();
        let layout = PreparedLayout::prepare(root, options, &resources).unwrap();
        let rect = layout.metrics(&key).unwrap().border_box;
        let selection = layout
            .select_paragraph(
                "page",
                LogicalPoint {
                    x: rect.x + 2.0,
                    y: rect.y + rect.height - 10.0,
                },
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            selection.text(),
            "First bold words and inline code followed by the rest of this paragraph."
        );
        assert!(selection.rectangles().len() > 1);
        assert!(
            layout
                .select_paragraph("page", LogicalPoint { x: 2.0, y: 2.0 })
                .unwrap()
                .is_none()
        );
    }
}
