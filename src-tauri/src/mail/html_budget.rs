//! How much work the HTML parser would do on a mail, measured by running it
//! (fork addition).
//!
//! html5ever, which ammonia parses with, has shapes whose cost grows with the
//! square of their size: hundreds of distinct formatting elements left open
//! and rebuilt in front of every later block (27 KB of HTML took 213 MB),
//! thousands of elements nested inside each other, one tag with a hundred
//! thousand attributes. Rather than guess at those shapes, this runs the same
//! parser in the same fragment mode over a sink that keeps no tree — only a
//! count of the elements the parser asks for — feeding it a little at a time
//! and stopping as soon as the count or the clock runs over. A mail that does
//! is shown as plain text. Real mail stays far below both limits.

use html5ever::interface::{ElementFlags, NodeOrText, QuirksMode, TreeSink};
use html5ever::tendril::{StrTendril, TendrilSink};
use html5ever::{local_name, ns, Attribute, ParseOpts, QualName};
use std::borrow::Cow;
use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

/// Elements the parser may create, counting every rebuilt formatting element.
/// A two-megabyte newsletter needs well under a hundred thousand.
const MAX_ELEMENTS: usize = 500_000;
/// Elements open inside each other; the parser walks this stack for every
/// tag, so depth costs the square of itself.
const MAX_DEPTH: usize = 3000;
/// Time the measuring pass may take: the last word on any shape the counts
/// above miss, such as a tag with a hundred thousand attributes.
const MAX_TIME: Duration = Duration::from_millis(1500);
/// Input fed between checks, so one step cannot run far past a limit.
const STEP_BYTES: usize = 512;

pub fn too_costly(html: &str) -> bool {
    let tally = Rc::new(Tally::default());
    let mut parser = html5ever::parse_fragment(
        Counter {
            tally: tally.clone(),
        },
        ParseOpts::default(),
        QualName::new(None, ns!(html), local_name!("div")),
        vec![],
        false,
    );
    let started = Instant::now();
    let mut rest = html;
    while !rest.is_empty() {
        let mut cut = rest.len().min(STEP_BYTES);
        while !rest.is_char_boundary(cut) {
            cut += 1;
        }
        let (step, after) = rest.split_at(cut);
        parser.process(StrTendril::from_slice(step));
        rest = after;
        if tally.over() || started.elapsed() > MAX_TIME {
            return true;
        }
    }
    parser.finish();
    tally.over() || started.elapsed() > MAX_TIME
}

#[derive(Default)]
struct Tally {
    created: Cell<usize>,
    deepest: Cell<usize>,
}

impl Tally {
    fn over(&self) -> bool {
        self.created.get() > MAX_ELEMENTS || self.deepest.get() > MAX_DEPTH
    }
}

/// A tree sink that builds nothing. Each handle carries only its element's
/// name, which the parser asks for, and how deep it was put in the tree.
struct Counter {
    tally: Rc<Tally>,
}

struct Node {
    name: QualName,
    depth: Cell<usize>,
}

type Handle = Rc<Node>;

impl Counter {
    fn node(&self, name: QualName) -> Handle {
        Rc::new(Node {
            name,
            depth: Cell::new(0),
        })
    }

    fn element(&self, name: QualName) -> Handle {
        let t = &self.tally;
        t.created.set(t.created.get() + 1);
        self.node(name)
    }

    fn place(&self, child: NodeOrText<Handle>, depth: usize) {
        if let NodeOrText::AppendNode(node) = child {
            node.depth.set(depth);
            let t = &self.tally;
            t.deepest.set(t.deepest.get().max(depth));
        }
    }
}

fn blank() -> QualName {
    QualName::new(None, ns!(), local_name!(""))
}

impl TreeSink for Counter {
    type Handle = Handle;
    type Output = ();
    type ElemName<'a> = &'a QualName;

    fn finish(self) {}
    fn parse_error(&self, _msg: Cow<'static, str>) {}
    fn get_document(&self) -> Handle {
        self.node(QualName::new(None, ns!(html), local_name!("html")))
    }
    fn elem_name<'a>(&'a self, target: &'a Handle) -> &'a QualName {
        &target.name
    }
    fn create_element(&self, name: QualName, _: Vec<Attribute>, _: ElementFlags) -> Handle {
        self.element(name)
    }
    fn create_comment(&self, _: StrTendril) -> Handle {
        self.node(blank())
    }
    fn create_pi(&self, _: StrTendril, _: StrTendril) -> Handle {
        self.node(blank())
    }
    fn append(&self, parent: &Handle, child: NodeOrText<Handle>) {
        self.place(child, parent.depth.get() + 1);
    }
    fn append_based_on_parent_node(&self, element: &Handle, _: &Handle, child: NodeOrText<Handle>) {
        self.place(child, element.depth.get() + 1);
    }
    fn append_doctype_to_document(&self, _: StrTendril, _: StrTendril, _: StrTendril) {}
    fn get_template_contents(&self, target: &Handle) -> Handle {
        target.clone()
    }
    fn same_node(&self, x: &Handle, y: &Handle) -> bool {
        Rc::ptr_eq(x, y)
    }
    fn set_quirks_mode(&self, _: QuirksMode) {}
    fn append_before_sibling(&self, sibling: &Handle, child: NodeOrText<Handle>) {
        self.place(child, sibling.depth.get());
    }
    fn add_attrs_if_missing(&self, _: &Handle, _: Vec<Attribute>) {}
    fn remove_from_parent(&self, _: &Handle) {}
    fn reparent_children(&self, _: &Handle, _: &Handle) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_mail_is_parsed() {
        let newsletter =
            "<table><tr><td><b>Hi</b> <font color=red>there</font></td></tr></table>".repeat(5000);
        assert!(!too_costly(&newsletter));
        assert!(!too_costly("<p>a < b and c > d</p><!-- <b><b><b> -->"));
        assert!(!too_costly(&"<p><b>sloppy".repeat(500)));
        assert!(!too_costly(&format!(
            "<img src=\"data:image/png;base64,{}\">",
            "A".repeat(300_000)
        )));
    }

    #[test]
    fn the_costly_shapes_are_refused() {
        let reopened: String = (0..500).map(|k| format!("<b a={k}>")).collect();
        assert!(too_costly(&format!(
            "<div>{reopened}</div>{}",
            "<div>x</div>".repeat(2000)
        )));
        // Hiding the end tags where the parser ignores them changes nothing:
        // this measures what the parser does, not what the text looks like.
        let hidden = format!("<table><td>{}</table>", "</b>".repeat(500));
        assert!(too_costly(&format!(
            "<div>{reopened}{hidden}</div>{}",
            "<div>x</div>".repeat(2000)
        )));
        assert!(too_costly(&"<div>".repeat(5000)));
        assert!(!too_costly(&"<div>".repeat(1000)));
        let attributes: String = (0..400_000).map(|k| format!(" a{k}=1")).collect();
        assert!(too_costly(&format!("<div{attributes}>")));
    }
}
