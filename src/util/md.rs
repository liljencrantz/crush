use crate::lang::ast::lexer::LanguageMode;
use crate::lang::errors::CrushResult;
use crate::util::highlight::{syntax_highlight, syntax_highlight_html};
use crate::util::html_escape;
use markdown::mdast::Node;
use markdown::{ParseOptions, to_mdast};
use std::cmp::{max, min};
use std::collections::{HashMap, HashSet};

static HEADER_START: &str = "\x1b[4m";
static HEADER_END: &str = "\x1b[0m";

static INLINE_CODE_START: &str = "\x1b[32m";
static INLINE_CODE_END: &str = "\x1b[0m";

pub fn render(s: &str, width: usize, colors: HashMap<String, String>) -> CrushResult<String> {
    let tree = to_mdast(s, &ParseOptions::default())?;
    //    println!("{}", s);
    //    println!("{:?}", tree);
    let mut state = State {
        pos: 0,
        width: max(20, min(width, 80)),
        indentation: 0,
        out: String::new(),
        is_list: false,
        named_bullet_width: None,
        colors,
    };
    recurse(tree, &mut state)?;
    Ok(state.out)
}

struct State {
    pos: usize,
    width: usize,
    indentation: usize,
    out: String,
    is_list: bool,
    named_bullet_width: Option<usize>,
    colors: HashMap<String, String>,
}

impl State {
    fn newline(&mut self) {
        self.out.push('\n');
        self.pos = self.indentation;
        self.out.push_str(&" ".repeat(self.indentation));
    }

    fn fits(&mut self, s: &str) -> bool {
        self.pos + s.len() <= self.width
    }
}

fn code_bulletpoint(node: &Node) -> Option<usize> {
    match node {
        Node::ListItem(li) => match (li.children.first(), li.children.len()) {
            (Some(Node::Paragraph(p)), 1) => match p.children.first() {
                Some(Node::InlineCode(c)) => Some(c.value.len()),
                _ => None,
            },
            _ => None,
        },
        _ => None,
    }
}

fn recurse(node: Node, state: &mut State) -> CrushResult<()> {
    match node {
        Node::Root(n) => {
            for child in n.children {
                recurse(child, state)?;
            }
        }
        Node::Blockquote(_) => {}
        Node::FootnoteDefinition(_) => {}
        Node::MdxJsxFlowElement(_) => {}
        Node::List(n) => {
            state.newline();
            state.is_list = true;
            let mut w = Some(0usize);
            for child in n.children.iter() {
                if let Some(nw) = code_bulletpoint(child) {
                    w = Some(max(nw, w.unwrap_or(0)));
                } else {
                    w = None;
                    break;
                }
            }

            if w.is_some() {
                state.named_bullet_width = w;
            }
            for child in n.children {
                recurse(child, state)?;
            }
            state.named_bullet_width = None;
            state.is_list = false;
        }
        Node::MdxjsEsm(_) => {}
        Node::Toml(_) => {}
        Node::Yaml(_) => {}
        Node::Break(_) => {}
        Node::InlineCode(n) => {
            if !state.fits(&n.value) {
                state.newline();
            }
            state.out.push_str(INLINE_CODE_START);
            state.out.push_str(&n.value);
            state.out.push_str(INLINE_CODE_END);
            state.pos += n.value.len();
        }
        Node::InlineMath(_) => {}
        Node::Delete(_) => {}
        Node::Emphasis(_) => {}
        Node::MdxTextExpression(_) => {}
        Node::FootnoteReference(_) => {}
        Node::Html(_) => {}
        Node::Image(_) => {}
        Node::ImageReference(_) => {}
        Node::MdxJsxTextElement(_) => {}
        Node::Link(_) => {}
        Node::LinkReference(_) => {}
        Node::Strong(_) => {}
        Node::Text(n) => {
            let mut first = true;
            for child in n.value.split(&[' ', '\n', '\r', '\t']) {
                if first {
                    first = false;
                } else {
                    state.out.push(' ');
                    state.pos += 1;
                }
                if child.len() == 0 {
                    continue;
                }
                if !state.fits(child) {
                    state.newline();
                }
                state.out.push_str(child);
                state.pos += child.len();
            }
        }
        Node::Code(n) => {
            state.newline();
            syntax_highlight_code(&n.value, state)?;
            // End the last line of code, so that whatever follows starts on a line of its own
            // and gets the same blank line before it as after a paragraph.
            state.newline();
        }
        Node::Math(_) => {}
        Node::MdxFlowExpression(_) => {}
        Node::Heading(n) => {
            state.newline();
            state.out.push_str(HEADER_START);
            for child in n.children {
                recurse(child, state)?;
            }
            state.out.push_str(HEADER_END);
        }
        Node::Table(_) => {}
        Node::ThematicBreak(_) => {}
        Node::TableRow(_) => {}
        Node::TableCell(_) => {}
        Node::ListItem(n) => {
            state.out.push_str(" * ");
            state.pos += 3;
            if let Some(w) = state.named_bullet_width {
                state.indentation = 4 + w;
                for child in n.children {
                    if let Node::Paragraph(p) = child {
                        let mut first = true;
                        for child in p.children {
                            if first {
                                if let Node::InlineCode(c) = child {
                                    let l = c.value.len();
                                    recurse(Node::InlineCode(c), state)?;
                                    state.out.push_str(&" ".repeat(w - l));
                                    state.pos += w - l;
                                }
                                first = false;
                            } else {
                                recurse(child, state)?;
                            }
                        }
                    }
                }
                state.indentation = 0;
            } else {
                state.indentation = 3;
                for child in n.children {
                    recurse(child, state)?;
                }
                state.indentation = 0;
            }
            state.newline();
        }
        Node::Definition(_) => {}
        Node::Paragraph(n) => {
            if !state.is_list {
                state.newline();
            }
            for child in n.children {
                recurse(child, state)?;
            }
            if !state.is_list {
                state.newline();
            }
        }
    }
    Ok(())
}

fn syntax_highlight_code(code: &String, state: &mut State) -> CrushResult<()> {
    match syntax_highlight(code, &state.colors, &None, LanguageMode::Command) {
        Ok(res) => {
            state.out.push_str(&res);
        }
        Err(_) => {
            state.out.push_str(code);
        }
    }
    state.pos = 0;
    Ok(())
}

/// Renders the same markdown `render` above renders for the terminal, as an
/// HTML fragment instead -- used by `help format=html`. A separate walk
/// rather than a shared one: the terminal renderer's `State` is all about
/// line-wrapping and indentation, none of which HTML output needs, while
/// HTML needs real tag nesting the terminal renderer has no reason to
/// track.
///
/// `own_names` is the set of this command's own argument names and
/// default/allowed values (see help.rs's call site) -- the "accepts the
/// following arguments" list the signature macro generates backtick-wraps
/// each one (e.g. `` `files` ``) purely for visual styling, not as a
/// cross-reference, but a plain InlineCode node carries no way to tell
/// that apart from a real ``` `$dns.query` ``` reference written by hand.
/// An argument happening to be named the same as some unrelated real
/// command (`files`, matching `$fs.files`) would otherwise turn into a
/// wrong link.
pub fn render_html(s: &str, own_names: &HashSet<String>) -> CrushResult<String> {
    let tree = to_mdast(s, &ParseOptions::default())?;
    let mut out = String::new();
    recurse_html(tree, own_names, &mut out)?;
    Ok(out)
}

fn recurse_html(node: Node, own_names: &HashSet<String>, out: &mut String) -> CrushResult<()> {
    match node {
        Node::Root(n) => {
            for child in n.children {
                recurse_html(child, own_names, out)?;
            }
        }
        Node::Blockquote(_) => {}
        Node::FootnoteDefinition(_) => {}
        Node::MdxJsxFlowElement(_) => {}
        Node::List(n) => {
            let tag = if n.ordered { "ol" } else { "ul" };
            out.push_str(&format!("<{tag}>\n"));
            for child in n.children {
                recurse_html(child, own_names, out)?;
            }
            out.push_str(&format!("</{tag}>\n"));
        }
        Node::MdxjsEsm(_) => {}
        Node::Toml(_) => {}
        Node::Yaml(_) => {}
        Node::Break(_) => out.push_str("<br>\n"),
        Node::InlineCode(n) => {
            let escaped = html_escape(&n.value);
            if own_names.contains(&n.value) {
                out.push_str(&format!("<code>{escaped}</code>"));
            } else {
                // data-ref marks this as a link candidate for the docs
                // generator, which is the only thing that knows whether
                // `n.value` is actually the path of a documented command
                // -- see syntax_highlight_html's doc comment for the same
                // split.
                out.push_str(&format!(
                    "<code data-ref=\"{escaped}\">{escaped}</code>"
                ));
            }
        }
        Node::InlineMath(_) => {}
        Node::Delete(_) => {}
        Node::Emphasis(n) => {
            out.push_str("<em>");
            for child in n.children {
                recurse_html(child, own_names, out)?;
            }
            out.push_str("</em>");
        }
        Node::MdxTextExpression(_) => {}
        Node::FootnoteReference(_) => {}
        Node::Html(_) => {}
        Node::Image(_) => {}
        Node::ImageReference(_) => {}
        Node::MdxJsxTextElement(_) => {}
        Node::Link(n) => {
            out.push_str(&format!("<a href=\"{}\">", html_escape(&n.url)));
            for child in n.children {
                recurse_html(child, own_names, out)?;
            }
            out.push_str("</a>");
        }
        Node::LinkReference(_) => {}
        Node::Strong(n) => {
            out.push_str("<strong>");
            for child in n.children {
                recurse_html(child, own_names, out)?;
            }
            out.push_str("</strong>");
        }
        Node::Text(n) => out.push_str(&html_escape(&n.value)),
        Node::Code(n) => {
            out.push_str("<pre><code>");
            match syntax_highlight_html(&n.value) {
                Ok(res) => out.push_str(&res),
                Err(_) => out.push_str(&html_escape(&n.value)),
            }
            out.push_str("</code></pre>\n");
        }
        Node::Math(_) => {}
        Node::MdxFlowExpression(_) => {}
        Node::Heading(n) => {
            let level = n.depth.clamp(1, 6);
            out.push_str(&format!("<h{level}>"));
            for child in n.children {
                recurse_html(child, own_names, out)?;
            }
            out.push_str(&format!("</h{level}>\n"));
        }
        Node::Table(_) => {}
        Node::ThematicBreak(_) => out.push_str("<hr>\n"),
        Node::TableRow(_) => {}
        Node::TableCell(_) => {}
        Node::ListItem(n) => {
            out.push_str("<li>");
            for child in n.children {
                recurse_html(child, own_names, out)?;
            }
            out.push_str("</li>\n");
        }
        Node::Definition(_) => {}
        Node::Paragraph(n) => {
            out.push_str("<p>");
            for child in n.children {
                recurse_html(child, own_names, out)?;
            }
            out.push_str("</p>\n");
        }
    }
    Ok(())
}
