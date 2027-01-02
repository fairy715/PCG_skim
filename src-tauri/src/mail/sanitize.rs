//! HTML email sanitization. Runs in Rust so unsanitized markup never crosses
//! the IPC boundary; the frontend additionally renders the result inside a
//! sandboxed iframe with a strict CSP.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

pub struct SanitizedHtml {
    pub html: String,
    pub blocked_images: usize,
}

/// CSS properties allowed in inline `style` attributes.
const STYLE_ALLOWED: &[&str] = &[
    "color",
    "background",
    "background-color",
    "font-family",
    "font-size",
    "font-weight",
    "font-style",
    "text-align",
    "text-decoration",
    "line-height",
    "letter-spacing",
    "margin",
    "margin-top",
    "margin-bottom",
    "margin-left",
    "margin-right",
    "padding",
    "padding-top",
    "padding-bottom",
    "padding-left",
    "padding-right",
    "border",
    "border-top",
    "border-bottom",
    "border-left",
    "border-right",
    "border-radius",
    "border-collapse",
    "border-spacing",
    "width",
    "max-width",
    "min-width",
    "height",
    "display",
    "vertical-align",
    "white-space",
    "word-break",
    "overflow-wrap",
    // Right-to-left mail (Persian, Arabic, Hebrew). Outlook marks its RTL
    // paragraphs with these rather than a `dir` attribute; values are checked
    // in `bidi_value_ok`.
    "direction",
    "unicode-bidi",
    // Only what we write ourselves around words of another: see `filter_style`.
    "overflow",
];

/// Around words that are another's: what is in it stays in it, and is not
/// drawn over what stands above.
const KEPT_IN: &str = "overflow:auto";

/// Only the values that set a direction. `bidi-override` and
/// `isolate-override` reorder the characters on screen against their logical
/// order — text that reads as one domain while spelling another.
fn bidi_value_ok(prop: &str, val: &str) -> bool {
    match prop {
        "direction" => matches!(val, "ltr" | "rtl"),
        "unicode-bidi" => matches!(val, "normal" | "embed" | "isolate" | "plaintext"),
        _ => true,
    }
}

/// CSS functions a mail may use: colours, arithmetic and gradients, none of
/// which load anything. Everything else — `url()`, `image-set()` (which takes
/// a bare string URL), `image()`, `expression()`, … — drops the declaration.
const STYLE_FUNCTIONS: &[&str] = &[
    "rgb",
    "rgba",
    "hsl",
    "hsla",
    "calc",
    "min",
    "max",
    "clamp",
    "linear-gradient",
    "radial-gradient",
    "repeating-linear-gradient",
    "repeating-radial-gradient",
];

fn functions_ok(val: &str) -> bool {
    val.match_indices('(').all(|(i, _)| {
        let name_start = val[..i]
            .rfind(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
            .map_or(0, |j| j + 1);
        let name = &val[name_start..i];
        // A bare `(` only nests inside calc() and friends.
        name.is_empty() || STYLE_FUNCTIONS.contains(&name)
    })
}

fn filter_style(value: &str) -> Option<String> {
    let mut kept = Vec::new();
    for decl in value.split(';') {
        let Some((prop, val)) = decl.split_once(':') else {
            continue;
        };
        let prop = prop.trim().to_lowercase();
        if !STYLE_ALLOWED.contains(&prop.as_str()) {
            continue;
        }
        // Drop an `!important` flag but KEEP the declaration. Bulk-mail
        // preheaders hide themselves with `display:none !important`; discarding
        // the whole declaration (as we used to) un-hid them, turning a screenful
        // of zero-width spacer glyphs into a giant blank scroll area. Inline
        // `!important` only maxes out specificity — which inline styles already
        // do — so it can't reach or override our iframe's protective stylesheet.
        let val = match val.find('!') {
            Some(i) => val[..i].trim(),
            None => val.trim(),
        };
        if val.is_empty() {
            continue;
        }
        let val_lower = val.to_lowercase();
        if !bidi_value_ok(&prop, &val_lower) {
            continue;
        }
        // No external fetches or layout escapes through CSS. Escapes and
        // comments go first: the browser reads `\75rl(` and `url/**/(` as
        // `url(`, which a substring check would not see.
        if val_lower.contains('\\')
            || val_lower.contains("/*")
            || !functions_ok(&val_lower)
            || val_lower.contains("fixed")
            || val_lower.contains("absolute")
        {
            continue;
        }
        // Nothing is pulled out of its place, over what is beside it.
        if prop.starts_with("margin") && val_lower.contains(['-', '(']) {
            continue;
        }
        if prop == "overflow" && val_lower != "auto" {
            continue;
        }
        // A viewport- or percentage-relative height lets email content size
        // itself to the iframe viewport, which our auto-height measurement then
        // grows — a feedback loop that ratchets the frame up to its cap. Email
        // bodies never legitimately need one (images use height:auto).
        if prop == "height"
            && (val_lower.contains('%')
                || val_lower.contains("vh")
                || val_lower.contains("vw")
                || val_lower.contains("vmin")
                || val_lower.contains("vmax"))
        {
            continue;
        }
        kept.push(format!("{prop}:{val}"));
    }
    // With a size to it, a box could cut words off that are then quoted unseen.
    if kept.iter().any(|decl| {
        ["width", "height", "max-", "min-"]
            .iter()
            .any(|p| decl.starts_with(p))
    }) {
        kept.retain(|decl| !decl.starts_with("overflow"));
    }
    if kept.is_empty() {
        None
    } else {
        Some(kept.join(";"))
    }
}

/// Resolve a `cid:` reference to the URL served by the `skim-cid` protocol.
/// (On Windows, Tauri custom protocols are exposed as `http://<scheme>.localhost/`.)
pub fn cid_url(message_id: i64, content_id: &str) -> String {
    format!(
        "http://skim-cid.localhost/{message_id}/{}",
        urlencode(content_id)
    )
}

fn urlencode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// The cleaner every received mail goes through, whatever it is cleaned for:
/// to be shown in the reading pane, or to be quoted in a reply. What may stay
/// — which elements, which attributes, which styles, where a link may point —
/// is decided here, once, so that the two can never drift apart. The one
/// thing that differs is what becomes of a picture's address, which
/// `image_src` answers: `None` takes the address away.
fn email_cleaner(
    image_src: impl Fn(&str) -> Option<String> + Send + Sync + 'static,
) -> ammonia::Builder<'static> {
    let tags: HashSet<&'static str> = [
        "a",
        "abbr",
        "b",
        "blockquote",
        "br",
        "caption",
        "center",
        "code",
        "col",
        "colgroup",
        "dd",
        "div",
        "dl",
        "dt",
        "em",
        "font",
        "h1",
        "h2",
        "h3",
        "h4",
        "h5",
        "h6",
        "hr",
        "i",
        "img",
        "li",
        "ol",
        "p",
        "pre",
        "q",
        "s",
        "small",
        "span",
        "strike",
        "strong",
        "sub",
        "sup",
        "table",
        "tbody",
        "td",
        "tfoot",
        "th",
        "thead",
        "tr",
        "u",
        "ul",
    ]
    .into();

    let mut builder = ammonia::Builder::empty();
    builder
        .tags(tags)
        .clean_content_tags(["script", "style", "svg", "math", "head", "title"].into())
        .generic_attributes(["style", "align", "valign", "dir"].into())
        .add_tag_attributes("a", ["href", "title"])
        .add_tag_attributes("img", ["src", "alt", "width", "height", "border"])
        .add_tag_attributes("td", ["colspan", "rowspan", "width", "height", "bgcolor"])
        .add_tag_attributes("th", ["colspan", "rowspan", "width", "height", "bgcolor"])
        .add_tag_attributes(
            "table",
            ["cellpadding", "cellspacing", "border", "width", "bgcolor"],
        )
        .add_tag_attributes("font", ["color", "size", "face"])
        // `cid`/`data` are allowed through so the img filter below can see
        // them; anchors are re-restricted to http/https/mailto in the filter.
        .url_schemes(["http", "https", "mailto", "cid", "data"].into())
        .link_rel(Some("noopener noreferrer"))
        .attribute_filter(move |element, attribute, value| {
            if attribute == "style" {
                return filter_style(value).map(Cow::Owned);
            }
            if element == "a" && attribute == "href" {
                let lower = value.trim().to_lowercase();
                if lower.starts_with("http://")
                    || lower.starts_with("https://")
                    || lower.starts_with("mailto:")
                {
                    // The warning about a link is looked up by its address, so
                    // nothing may be in it that is read one way here and
                    // another in the window.
                    let plain = value.replace(|c: char| c.is_control(), "");
                    return Some(Cow::Owned(plain.replace('\u{a0}', "%C2%A0")));
                }
                return None;
            }
            if element == "img" && attribute == "src" {
                return image_src(value).map(Cow::Owned);
            }
            Some(Cow::Borrowed(value))
        });
    builder
}

/// One of several HTML parts of a mail, with nothing in it left open that
/// would reach into the next. It is cleaned once more when it is shown.
pub fn by_itself(html: &str) -> String {
    if crate::mail::html_budget::too_costly(html) {
        return text_to_html(&crate::mail::parse::html_to_text(html));
    }
    let clean = email_cleaner(|value| Some(value.to_string())).clean(html);
    format!("<div style=\"{KEPT_IN}\">{clean}</div>")
}

/// Sanitize an HTML email body.
///
/// * `message_id` — used to resolve `cid:` inline images.
/// * `allow_remote_images` — when false, http(s) image sources are emptied
///   and counted so the UI can offer a "show images" bar.
pub fn sanitize_email_html(
    html: &str,
    message_id: i64,
    allow_remote_images: bool,
) -> SanitizedHtml {
    // A shape that would cost the parser minutes or gigabytes is shown as
    // the text it holds (see html_budget).
    if crate::mail::html_budget::too_costly(html) {
        return SanitizedHtml {
            html: text_to_html(&crate::mail::parse::html_to_text(html)),
            blocked_images: 0,
        };
    }
    let blocked = Arc::new(AtomicUsize::new(0));
    let blocked_in_filter = blocked.clone();

    let builder = email_cleaner(move |value| {
        let lower = value.trim().to_lowercase();
        if let Some(cid) = lower.strip_prefix("cid:") {
            return Some(cid_url(message_id, cid.trim()));
        }
        if lower.starts_with("data:image/") {
            return Some(value.to_string());
        }
        if lower.starts_with("http://") || lower.starts_with("https://") {
            if allow_remote_images {
                return Some(value.to_string());
            }
            blocked_in_filter.fetch_add(1, Ordering::Relaxed);
            return Some(String::new());
        }
        None
    });

    let html = builder.clean(html).to_string();
    SanitizedHtml {
        html,
        blocked_images: blocked.load(Ordering::Relaxed),
    }
}

/// The HTML version of a message being sent (fork addition).
pub struct OutgoingHtml {
    /// A complete HTML document, safe to put in the mail.
    pub html: String,
    /// The content ids of the draft's own images that the body shows, each
    /// once, in the order they appear — the images to send with it.
    pub images: Vec<String>,
}

/// One piece of serialized HTML: a tag, or the text between two tags.
enum Piece<'a> {
    Tag(&'a str),
    Text(&'a str),
}

/// Split what the sanitizer wrote into tags and text. Its serializer escapes
/// `<` and `>` in text and `"` in attribute values (which it always puts in
/// double quotes), so a tag runs from `<` to the first `>` outside quotes.
fn pieces(html: &str) -> Vec<Piece<'_>> {
    let bytes = html.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            let mut j = i + 1;
            let mut quoted = false;
            while j < bytes.len() {
                match bytes[j] {
                    b'"' => quoted = !quoted,
                    b'>' if !quoted => break,
                    _ => {}
                }
                j += 1;
            }
            let end = (j + 1).min(bytes.len());
            out.push(Piece::Tag(&html[i..end]));
            i = end;
        } else {
            let end = html[i..].find('<').map_or(bytes.len(), |k| i + k);
            out.push(Piece::Text(&html[i..end]));
            i = end;
        }
    }
    out
}

/// Keep runs of spaces the way they were typed. HTML shows any run as one
/// space and drops the ones that start a line, which would flatten an indented
/// list or a hand-aligned column that the plain-text version of the same
/// message keeps. A tab counts as four.
fn keep_spaces(text: &str, mut line_start: bool) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != ' ' && c != '\t' {
            out.push(c);
            line_start = false;
            continue;
        }
        let mut width = if c == '\t' { 4 } else { 1 };
        while let Some(next) = chars.peek().copied().filter(|n| *n == ' ' || *n == '\t') {
            width += if next == '\t' { 4 } else { 1 };
            chars.next();
        }
        // An ordinary space first where there is a word before it, so the
        // line can still wrap there (and an address ends there); hard spaces
        // for the rest.
        if !line_start {
            out.push(' ');
            width -= 1;
        }
        for _ in 0..width {
            out.push_str("&nbsp;");
        }
        line_start = false;
    }
    out
}

macro_rules! outgoing_font {
    () => {
        "font-family:'Segoe UI','Microsoft JhengHei','Microsoft YaHei',Arial,sans-serif;font-size:14px"
    };
}

/// The look of a message with an HTML body: the font every part of it is
/// written in.
const OUTGOING_FONT: &str = outgoing_font!();

/// What a pasted table carries on its `<table>`: nothing of its own. The
/// font is said again because some mail programs do not pass the one on the
/// block around a table down into its cells.
const OUTGOING_TABLE_STYLE: &str = concat!("border-collapse:collapse;", outgoing_font!());

/// A CSS length a table may use: a number and a unit, a percentage, or zero.
fn table_length_ok(token: &str) -> bool {
    const UNITS: [&str; 11] = [
        "px", "pt", "rem", "em", "ex", "ch", "cm", "mm", "in", "pc", "%",
    ];
    if token.is_empty() || token.len() > 12 {
        return false;
    }
    let Some(number) = UNITS.iter().find_map(|unit| token.strip_suffix(unit)) else {
        return token == "0";
    };
    let digits = number.bytes().filter(u8::is_ascii_digit).count();
    let dots = number.bytes().filter(|b| *b == b'.').count();
    digits > 0 && dots <= 1 && digits + dots == number.len()
}

/// A colour a table may use: `#rgb`, `#rrggbb`, a plain name, or `rgb()` /
/// `rgba()` of numbers. Nothing else that has a bracket in it.
fn table_colour_ok(token: &str) -> bool {
    if let Some(hex) = token.strip_prefix('#') {
        return matches!(hex.len(), 3 | 6) && hex.bytes().all(|b| b.is_ascii_hexdigit());
    }
    if let Some(inside) = token
        .strip_prefix("rgba(")
        .or_else(|| token.strip_prefix("rgb("))
        .and_then(|rest| rest.strip_suffix(')'))
    {
        let numbers: Vec<&str> = inside.split(',').map(str::trim).collect();
        return matches!(numbers.len(), 3 | 4)
            && numbers.iter().all(|n| {
                let n = n.strip_suffix('%').unwrap_or(n);
                !n.is_empty()
                    && n.len() <= 6
                    && n.bytes().all(|b| b.is_ascii_digit() || b == b'.')
                    && n.bytes().any(|b| b.is_ascii_digit())
            });
    }
    (3..=24).contains(&token.len()) && token.bytes().all(|b| b.is_ascii_lowercase())
}

/// Split a value at its spaces, a bracketed group staying whole.
fn table_tokens(value: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut start = None;
    for (i, c) in value.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            _ => {}
        }
        if c.is_whitespace() && depth == 0 {
            if let Some(from) = start.take() {
                out.push(&value[from..i]);
            }
        } else if start.is_none() {
            start = Some(i);
        }
    }
    if let Some(from) = start {
        out.push(&value[from..]);
    }
    out
}

/// Whether `value` is something `property` may say in a table that is sent.
/// Each property has its own short grammar; what does not fit is dropped.
fn table_value_ok(property: &str, value: &str) -> bool {
    let tokens = table_tokens(value);
    let all = |ok: fn(&str) -> bool, most: usize| {
        (1..=most).contains(&tokens.len()) && tokens.iter().all(|t| ok(t))
    };
    match property {
        "color" | "background-color" => tokens.len() == 1 && table_colour_ok(tokens[0]),
        "border" | "border-top" | "border-right" | "border-bottom" | "border-left" => all(
            |t| {
                matches!(
                    t,
                    "thin"
                        | "medium"
                        | "thick"
                        | "none"
                        | "hidden"
                        | "solid"
                        | "dashed"
                        | "dotted"
                        | "double"
                        | "groove"
                        | "ridge"
                        | "inset"
                        | "outset"
                ) || table_length_ok(t)
                    || table_colour_ok(t)
            },
            3,
        ),
        "font-weight" => all(
            |t| {
                matches!(t, "normal" | "bold" | "bolder" | "lighter")
                    || (t.len() == 3 && t.ends_with("00") && t.as_bytes()[0].is_ascii_digit())
            },
            1,
        ),
        "font-style" => all(|t| matches!(t, "normal" | "italic" | "oblique"), 1),
        "text-decoration" => all(
            |t| matches!(t, "none" | "underline" | "line-through" | "overline"),
            3,
        ),
        "text-align" => all(
            |t| matches!(t, "left" | "right" | "center" | "justify" | "start" | "end"),
            1,
        ),
        "vertical-align" => all(|t| matches!(t, "top" | "middle" | "bottom" | "baseline"), 1),
        "width" => all(|t| t == "auto" || table_length_ok(t), 1),
        "padding" => all(table_length_ok, 4),
        _ => false,
    }
}

/// The `style` of a cell, a column or a stretch of text inside a pasted
/// table, reduced to what such a table may say: lines, fill and text colour,
/// bold, italic, underline and strike, alignment, a width, the padding.
///
/// Everything else goes — `position`, `behavior`, `background` and its
/// images, fonts, sizes. So does any declaration whose value has in it a
/// backslash (CSS reads `\75rl(` as `url(`), a comment, `@`, a quote,
/// `url(`, `expression(` or `!important`; and what is left must still fit
/// the property's own grammar, which has no room for a bracket other than
/// `rgb()` of numbers.
fn table_style(value: &str) -> Option<String> {
    let mut kept = Vec::new();
    for decl in value.split(';') {
        let Some((property, val)) = decl.split_once(':') else {
            continue;
        };
        let property = property.trim().to_ascii_lowercase();
        let val = val.trim().to_ascii_lowercase();
        if val.is_empty()
            || val.len() > 80
            || !val.is_ascii()
            || val.contains(['\\', '@', '"', '\'', '<', '>', '{', '}', '!'])
            || val.contains("/*")
            || val.contains("*/")
            || val.contains("url(")
            || val.contains("expression(")
            || val.contains("import")
        {
            continue;
        }
        if table_value_ok(&property, &val) {
            kept.push(format!("{property}:{val}"));
        }
    }
    (!kept.is_empty()).then(|| kept.join(";"))
}

/// The name of a serialized tag: `td` for `<td style="…">` and for `</td>`.
/// Elements that have no closing tag.
const VOID: &[&str] = &["area", "br", "col", "hr", "img", "wbr"];

fn tag_name(tag: &str) -> &str {
    let name = tag.trim_start_matches('<').trim_start_matches('/');
    let end = name
        .find(|c: char| !c.is_ascii_alphanumeric())
        .unwrap_or(name.len());
    &name[..end]
}

/// Clean the HTML body of a draft before it is sent, and wrap it into a
/// complete document.
///
/// The composer's HTML is not trusted any more than a stranger's: this is the
/// last stop before it leaves under the user's name, and it stands on its
/// own, whatever the composer did or did not clean. The allow-list is far
/// narrower than the one for reading mail — only what the composer itself
/// writes: text and how it looks, line breaks, plain blocks, images, and
/// pasted tables.
///
/// * Scripts, styles, event handlers, frames, forms and every attribute not
///   named below are dropped.
/// * An `<img>` survives only when it points at `cid:` + one of `own_images`
///   (the content ids of the images staged on this very draft). Anything else
///   — a remote address (pasted web content is full of tracking pixels),
///   `data:`, a content id from somewhere else — is removed with its tag.
/// * A table keeps its rows, cells and columns, `colspan`/`rowspan`, and on
///   cells and columns a `style` cut down by [`table_style`].
/// * Bold, italic, underline, strike, coloured text and links to `http`,
///   `https` and `mailto` addresses are kept, in a table and out of it.
///
/// `None` when nothing is left to send as HTML, or when the markup has a
/// shape that would cost the parser minutes (see `html_budget`): the message
/// then goes out as the plain text it always carries.
pub fn outgoing_html(html: &str, own_images: &[&str]) -> Option<OutgoingHtml> {
    let own = outgoing_body(html, own_images)?;
    Some(OutgoingHtml {
        html: outgoing_document(&own_block(&own.body), own.any_table),
        images: own.images,
    })
}

/// A draft's body, cleaned for sending, before anything is put around it.
struct OutgoingBody {
    body: String,
    /// The content ids of the draft's own images it shows, each once, in the
    /// order they appear.
    images: Vec<String>,
    any_table: bool,
}

/// The cleaning [`outgoing_html`] describes.
fn outgoing_body(html: &str, own_images: &[&str]) -> Option<OutgoingBody> {
    if crate::mail::html_budget::too_costly(html) {
        return None;
    }
    let own: HashSet<String> = own_images.iter().map(|id| id.to_string()).collect();

    // The library's own defaults allow a good many attributes (`title`,
    // `lang`, `align`, `width`, …) on the tags it knows: name every one that
    // is allowed here instead.
    let attributes: HashMap<&str, HashSet<&str>> = [
        ("img", ["src", "alt"].into()),
        ("td", ["colspan", "rowspan", "style"].into()),
        ("th", ["colspan", "rowspan", "style"].into()),
        ("col", ["style"].into()),
        ("span", ["style"].into()),
        ("a", ["href"].into()),
    ]
    .into();
    let mut builder = ammonia::Builder::empty();
    builder
        .tags(
            [
                "br", "div", "p", "img", "table", "colgroup", "col", "thead", "tbody", "tfoot",
                "tr", "td", "th", "b", "i", "u", "s", "span", "a",
            ]
            .into(),
        )
        .clean_content_tags(
            [
                "script", "style", "svg", "math", "head", "title", "iframe", "object", "embed",
                "noscript", "template", "textarea", "select",
            ]
            .into(),
        )
        .generic_attributes(HashSet::new())
        .tag_attributes(attributes)
        // `cid` for the images; the rest for links in a table. Where each
        // may be used is decided in the filter below.
        .url_schemes(["cid", "http", "https", "mailto"].into())
        .url_relative(ammonia::UrlRelative::Deny)
        .link_rel(Some("noopener noreferrer"))
        // Mail programs that honour it keep a wide screenshot inside the
        // reader's window; the rest show it at its own size.
        .set_tag_attribute_value("img", "style", "max-width:100%;height:auto")
        .set_tag_attribute_value("table", "style", OUTGOING_TABLE_STYLE)
        .attribute_filter(
            move |element, attribute, value| match (element, attribute) {
                ("img", "src") => {
                    let value = value.trim();
                    let id = value
                        .get(..4)
                        .filter(|scheme| scheme.eq_ignore_ascii_case("cid:"))
                        .map(|_| value[4..].trim())?;
                    own.contains(id).then(|| Cow::Owned(format!("cid:{id}")))
                }
                ("a", "href") => {
                    let lower = value.trim().to_ascii_lowercase();
                    (lower.starts_with("http://")
                        || lower.starts_with("https://")
                        || lower.starts_with("mailto:"))
                    .then_some(Cow::Borrowed(value))
                }
                ("td" | "th" | "col" | "span", "style") => table_style(value).map(Cow::Owned),
                ("td" | "th", "colspan" | "rowspan") => value
                    .trim()
                    .parse::<u16>()
                    .ok()
                    .filter(|n| (1..=1000).contains(n))
                    .map(|n| Cow::Owned(n.to_string())),
                _ => Some(Cow::Borrowed(value)),
            },
        );
    let clean = builder.clean(html).to_string();

    let mut body = String::with_capacity(clean.len());
    let mut images: Vec<String> = Vec::new();
    // Whether the next text starts a line, where HTML would drop its spaces.
    let mut line_start = true;
    // Whether anything a reader would see is left: a word or an image.
    let mut anything = false;
    // How many tables the walk is inside of, and whether it met any.
    let mut tables = 0usize;
    let mut any_table = false;
    // The links that are open: whether each was kept.
    let mut links: Vec<bool> = Vec::new();
    // Text not written out yet, each stretch with the tags before it that
    // only say how it looks, and such tags with no text after them so far.
    let mut run: Vec<(String, String)> = Vec::new();
    let mut looks = String::new();
    fn flush(body: &mut String, run: &mut Vec<(String, String)>, looks: &mut String) {
        link_pieces(body, run);
        run.clear();
        body.push_str(looks);
        looks.clear();
    }
    for piece in pieces(&clean) {
        match piece {
            Piece::Tag(tag) if matches!(tag_name(tag), "b" | "i" | "u" | "s" | "span") => {
                looks.push_str(tag);
            }
            Piece::Tag(tag) if tag.starts_with("<img") => {
                // Without a source it shows nothing (or a broken-image box):
                // the filter above refused where it pointed.
                let Some(id) = tag
                    .split_once(" src=\"cid:")
                    .and_then(|(_, rest)| rest.split_once('"'))
                    .map(|(id, _)| id)
                else {
                    continue;
                };
                if !images.iter().any(|seen| seen == id) {
                    images.push(id.to_string());
                }
                flush(&mut body, &mut run, &mut looks);
                body.push_str(tag);
                line_start = false;
                anything = true;
            }
            Piece::Tag(tag) => {
                let closing = tag.starts_with("</");
                match tag_name(tag) {
                    "table" if closing => tables = tables.saturating_sub(1),
                    "table" => {
                        tables += 1;
                        any_table = true;
                    }
                    "a" if closing => {
                        if !links.pop().unwrap_or(false) {
                            continue;
                        }
                    }
                    "a" => {
                        // One that lost its address is not a link.
                        let keep = tag.contains(" href=\"");
                        links.push(keep);
                        if !keep {
                            continue;
                        }
                    }
                    _ => {}
                }
                flush(&mut body, &mut run, &mut looks);
                body.push_str(tag);
                line_start |= tag_name(tag) != "a";
            }
            Piece::Text(text) => {
                // A table's text is laid out by its cells: spaces are left
                // to HTML (a hard space between rows would be thrown out of
                // the table by whatever reads it).
                let spaced = if tables > 0 {
                    text.to_string()
                } else {
                    keep_spaces(text, line_start)
                };
                // What is a link already is not made one twice.
                if links.iter().any(|kept| *kept) {
                    flush(&mut body, &mut run, &mut looks);
                    body.push_str(&spaced);
                } else {
                    run.push((std::mem::take(&mut looks), spaced));
                }
                // Nor is a space shown right after another one, whatever tag
                // stands between them.
                line_start = text.ends_with([' ', '\t']);
                anything |= !text.trim().is_empty();
            }
        }
    }
    flush(&mut body, &mut run, &mut looks);
    if !anything {
        return None;
    }
    Some(OutgoingBody {
        body,
        images,
        any_table,
    })
}

/// What the user wrote, in the message's plain default look, on a block of
/// its own: mail programs that ignore a style on <body> still honour it
/// here.
fn own_block(body: &str) -> String {
    format!("<div style=\"{OUTGOING_FONT}\">{body}</div>")
}

/// The complete HTML document a message is sent as, around `inside`.
fn outgoing_document(inside: &str, any_table: bool) -> String {
    // Said once more for the cells themselves, for the mail programs that
    // take a table's font from neither the block around it nor the table.
    let head_style = if any_table {
        format!("<style>table,td,th{{{OUTGOING_FONT}}}</style>")
    } else {
        String::new()
    };
    format!(
        "<!DOCTYPE html>\r\n<html><head><meta http-equiv=\"Content-Type\" \
         content=\"text/html; charset=utf-8\">{head_style}</head>\r\n<body>{inside}</body></html>\r\n"
    )
}

/// The original a reply or forward quotes, cleaned (fork addition — see
/// pcg/寫信格式設計.md, stage 3).
pub struct QuotedHtml {
    /// A stretch of HTML — every element in it closed, nothing in it that
    /// could run or load from anywhere. Not a document.
    pub html: String,
    /// The content ids of the images it shows, each once, in the order they
    /// appear.
    pub images: Vec<String>,
    any_table: bool,
}

/// Whether an element's own style hides it with everything in it. Of several
/// values the last that means anything counts, as in the reading pane.
fn hides(tag: &str) -> bool {
    styles_of(tag)
        .filter(|(prop, _)| *prop == "display")
        .map(|(_, val)| val.to_ascii_lowercase())
        .filter(|val| {
            [
                "none",
                "block",
                "flex",
                "grid",
                "contents",
                "list-item",
                "flow-root",
            ]
            .contains(&val.as_str())
                || val.starts_with("inline")
                || val.starts_with("table")
        })
        .last()
        .is_some_and(|val| val == "none")
}

/// The size an element gives its text, if it says: whether that is nothing
/// anyone could read. Not inherited blindly — a table cell is often set to 0
/// to close the gaps between blocks that say their own size.
fn zero_size(tag: &str) -> Option<bool> {
    styles_of(tag)
        .filter(|(prop, _)| *prop == "font-size")
        .filter_map(|(_, val)| size_of_text(&val.to_ascii_lowercase()))
        .last()
        // `<font size="3">` is a size of its own.
        .or_else(|| {
            let own = tag.starts_with("<font") && attribute(tag, "size").is_some();
            own.then_some(Seen::Yes)
        })
        .and_then(Seen::by_itself)
}

/// Whether a value makes text that can be seen.
#[derive(Clone, Copy)]
enum Seen {
    Yes,
    No,
    /// As much as that of the element around it.
    AsAround,
}
impl Seen {
    /// Whether it hides the text, if it says so without the one around it.
    fn by_itself(self) -> Option<bool> {
        match self {
            Seen::Yes => Some(false),
            Seen::No => Some(true),
            Seen::AsAround => None,
        }
    }
}

/// Values that take over what the element around it has.
const TAKEN_OVER: [&str; 4] = ["inherit", "unset", "revert", "revert-layer"];

/// The same of a font size; `None` for what is not one.
fn size_of_text(val: &str) -> Option<Seen> {
    let of_around = ["smaller", "larger"];
    if TAKEN_OVER.contains(&val) || of_around.contains(&val) {
        return Some(Seen::AsAround);
    }
    let unseen = unreadable_size(val)?;
    let unit = val.trim_start_matches(|c: char| c.is_ascii_digit() || "+-.".contains(c));
    Some(match (unseen, unit) {
        (true, _) => Seen::No,
        // One and a half times nothing is nothing.
        (false, "em" | "ex" | "ch" | "%") => Seen::AsAround,
        _ => Seen::Yes,
    })
}

/// Whether a font size is too small to see; `None` for what is not a size.
fn unreadable_size(val: &str) -> Option<bool> {
    if let Some((function, inside)) = val.split_once('(') {
        let mut numbers = inside
            .split(|c: char| !c.is_ascii_digit() && c != '.')
            .filter_map(|n| n.parse::<f32>().ok());
        return Some(match function.trim() {
            "min" => numbers.any(|n| n == 0.0),
            _ => numbers.all(|n| n == 0.0),
        });
    }
    let unit = val.trim_start_matches(|c: char| c.is_ascii_digit() || "+-.".contains(c));
    let Ok(number) = val[..val.len() - unit.len()].parse::<f32>() else {
        let named = ["small", "medium", "large", "initial"];
        return named
            .iter()
            .any(|name| val.ends_with(name))
            .then_some(false);
    };
    Some(match unit {
        "px" | "pt" => number < 1.0,
        "em" | "rem" | "ex" | "ch" | "cm" | "in" | "pc" | "vw" | "vh" => number < 0.05,
        "mm" => number < 0.3,
        "%" => number < 5.0,
        "" if number == 0.0 => true,
        _ => return None,
    })
}

/// The colour an element gives its text, if it says: whether that is none.
fn clear_color(tag: &str) -> Option<bool> {
    styles_of(tag)
        .filter(|(prop, _)| *prop == "color")
        .map(|(_, val)| {
            let val = val.to_ascii_lowercase();
            if TAKEN_OVER.contains(&val.as_str()) || val == "currentcolor" {
                return None;
            }
            if let Some(hex) = val.strip_prefix('#') {
                return Some(
                    matches!(hex.len(), 4 | 8)
                        && hex[hex.len() / 4 * 3..].bytes().all(|b| b == b'0'),
                );
            }
            let alpha = || {
                let inside = val.split_once('(')?.1.trim_end_matches(')');
                let parts: Vec<&str> = inside
                    .split([',', '/', ' '])
                    .filter(|part| !part.is_empty())
                    .collect();
                parts.get(3)?.trim_end_matches('%').parse::<f32>().ok()
            };
            Some(val == "transparent" || alpha().is_some_and(|a| a < 0.02))
        })
        .last()
        .or_else(|| {
            let own = tag.starts_with("<font") && attribute(tag, "color").is_some();
            own.then_some(Some(false))
        })
        .flatten()
}

/// What an attribute of a serialized tag says, as it is written there.
fn attribute<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let mut rest = tag;
    // Each value is in quotes, with those in it written as entities: what
    // looks like an attribute inside of one is none.
    while let Some((before, after)) = rest.split_once("=\"") {
        let (value, next) = after.split_once('"')?;
        if before.rsplit(char::is_whitespace).next() == Some(name) {
            return Some(value);
        }
        rest = next;
    }
    None
}

/// The declarations [`filter_style`] left on a serialized tag.
fn styles_of(tag: &str) -> impl Iterator<Item = (&str, &str)> {
    attribute(tag, "style")
        .unwrap_or_default()
        .split(';')
        .filter_map(|decl| decl.split_once(':'))
        .map(|(prop, val)| (prop.trim(), val.trim()))
}

/// Clean a received message's HTML to be quoted in a reply or a forward.
///
/// Text its sender hid is left out: whoever quotes it has not seen it, and
/// would pass it on under their own name.
///
/// The rules are the reading pane's own ([`email_cleaner`]): what a message
/// looks like when it is read is what it looks like quoted. Pictures are
/// where the two part, because a quote is sent on:
///
/// * `images` names the pictures that may stay — the content id the HTML
///   refers to one by (compared without regard to case), and the content id
///   to write in its place. An `<img>` pointing at `cid:` + one of those is
///   kept, pointing at the new id.
/// * Every other `<img>` is taken out, tag and all: remote ones (a quote
///   must not carry a sender's tracking pixel to the next reader, and mail
///   that is sent holds its own pictures), `data:` ones, and a `cid:` that
///   is not in `images`.
///
/// It is run when the quote is made, with the original's inline images
/// mapped to fresh ids, and again on the stored result every time it is
/// shown or sent, with the draft's own images mapped to themselves — what
/// is stored is trusted no more than what arrived.
///
/// `None` when nothing a reader would see is left, or when the markup has a
/// shape that would cost the parser minutes (see `html_budget`).
pub fn quote_html(html: &str, images: &HashMap<String, String>) -> Option<QuotedHtml> {
    quote_with(html, images, |id| format!("cid:{id}"))
}

/// A draft's stored quote as the composer shows it: cleaned once more, its
/// images addressed through the `skim-cid` protocol (see `lib.rs`) instead
/// of by `cid:`. Only the draft's own images (`own_images`) survive.
pub fn quote_for_display(html: &str, own_images: &[&str], draft_id: i64) -> Option<String> {
    quote_with(html, &own_map(own_images), |id| {
        format!(
            "http://skim-cid.localhost/draft/{draft_id}/{}",
            urlencode(id)
        )
    })
    .map(|quote| quote.html)
}

/// Each of a draft's own images, standing for itself.
fn own_map(own_images: &[&str]) -> HashMap<String, String> {
    own_images
        .iter()
        .map(|id| (id.to_string(), id.to_string()))
        .collect()
}

fn quote_with(
    html: &str,
    images: &HashMap<String, String>,
    address: impl Fn(&str) -> String,
) -> Option<QuotedHtml> {
    if crate::mail::html_budget::too_costly(html) {
        return None;
    }
    let known: HashMap<String, String> = images
        .iter()
        .map(|(named, own)| (named.to_lowercase(), own.clone()))
        .collect();
    let clean = email_cleaner(move |value| {
        let value = value.trim();
        let named = value
            .get(..4)
            .filter(|scheme| scheme.eq_ignore_ascii_case("cid:"))
            .map(|_| value[4..].trim())?;
        known
            .get(&named.to_lowercase())
            .map(|own| format!("cid:{own}"))
    })
    .clean(html)
    .to_string();

    let mut out = String::with_capacity(clean.len());
    let mut shown: Vec<String> = Vec::new();
    // Whether anything a reader would see is left: a word or an image.
    let mut anything = false;
    let mut any_table = false;
    // Of each element that is open: whether it is hidden, and whether its
    // text has no size or no colour. (The serializer closes all it opens.)
    let mut open: Vec<(bool, bool, bool)> = Vec::new();
    for piece in pieces(&clean) {
        let (hidden, sizeless, clear) = open.last().copied().unwrap_or_default();
        match &piece {
            Piece::Tag(tag) if tag.starts_with("</") => {
                open.pop();
            }
            Piece::Tag(tag) if VOID.contains(&tag_name(tag)) => {
                if hides(tag) {
                    continue;
                }
            }
            Piece::Tag(tag) => {
                let hidden = hidden || hides(tag);
                open.push((
                    hidden,
                    zero_size(tag).unwrap_or(sizeless),
                    clear_color(tag).unwrap_or(clear),
                ));
                if hidden {
                    continue;
                }
            }
            Piece::Text(_) if sizeless || clear => continue,
            Piece::Text(_) => {}
        }
        if hidden {
            continue;
        }
        match piece {
            Piece::Tag(tag) if tag.starts_with("<img") => {
                // Without a source it shows nothing (or a broken-image box):
                // the filter above refused where it pointed.
                let Some((before, (id, after))) = tag
                    .split_once(" src=\"cid:")
                    .and_then(|(before, rest)| Some((before, rest.split_once('"')?)))
                else {
                    continue;
                };
                // A content id made here is hex, `@` and a host name. One
                // that is anything else is not written into a tag by hand.
                if id.is_empty()
                    || !id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"@._-".contains(&b))
                {
                    continue;
                }
                if !shown.iter().any(|seen| seen == id) {
                    shown.push(id.to_string());
                }
                out.push_str(before);
                out.push_str(" src=\"");
                out.push_str(&escape_text(&address(id)));
                out.push('"');
                out.push_str(after);
                anything = true;
            }
            Piece::Tag(tag) => {
                any_table |= tag_name(tag) == "table";
                out.push_str(tag);
            }
            Piece::Text(text) => {
                anything |= !text.trim().is_empty();
                out.push_str(text);
            }
        }
    }
    anything.then_some(QuotedHtml {
        html: out,
        images: shown,
        any_table,
    })
}

/// The look of the block an original is quoted in: set in from the left
/// behind a thin rule, the way mail programs draw a quote. The font is said
/// here too, so that words the original left unstyled read like the rest of
/// the message.
const OUTGOING_QUOTE_STYLE: &str = concat!(
    "margin:0 0 0 0.8ex;border-left:1px solid #cccccc;padding-left:1ex;",
    outgoing_font!()
);

/// Text with the characters HTML reads as markup written out.
fn escape_text(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Plain text as the HTML body of a draft writes it: escaped, a `<br>` for
/// each line end. The same as the composer's own (`partsToHtml` in
/// `src/lib/bodyHtml.ts`), so that text put into an HTML body from here
/// reads back exactly as text typed there.
pub fn text_as_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('\n', "<br>")
}

/// The HTML version of a message that quotes its original with its
/// formatting: the user's own body, the "On … wrote:" line, and the original
/// in a quote block.
///
/// * The body is cleaned exactly as [`outgoing_html`] cleans it. A body that
///   is plain text (`body_html` is `None`, or holds nothing to show) is
///   written out literally from `body_text` and put through the same
///   cleaning, which keeps its spacing and makes its addresses links.
/// * `head` is text, not markup.
/// * `quote` — the draft's stored quote — is cleaned again by
///   [`quote_html`]; of its images only the draft's own (`own_images`) stay.
///   What comes out of that is a closed stretch of HTML, so nothing in it
///   can end the block it is put in.
///
/// `None` when the quote has nothing left to show or would cost too much to
/// parse: the caller then sends the message without an HTML quote.
pub fn outgoing_html_quoting(
    body_html: Option<&str>,
    body_text: &str,
    own_images: &[&str],
    head: &str,
    quote: &str,
) -> Option<OutgoingHtml> {
    let quoted = quote_html(quote, &own_map(own_images))?;
    let own = body_html
        .and_then(|html| outgoing_body(html, own_images))
        .or_else(|| outgoing_body(&text_as_html(body_text), &[]));

    let mut inside = String::with_capacity(quoted.html.len() + 512);
    let mut images: Vec<String> = Vec::new();
    let mut any_table = quoted.any_table;
    if let Some(own) = own {
        inside.push_str(&own_block(&own.body));
        images = own.images;
        any_table |= own.any_table;
    }
    let head = escape_text(head.trim());
    if !head.is_empty() {
        // A blank line between the user's last line and this one.
        let gap = if inside.is_empty() { "" } else { "<br>" };
        inside.push_str(&format!("<div style=\"{OUTGOING_FONT}\">{gap}{head}</div>"));
    }
    inside.push_str(&format!(
        "<blockquote style=\"{OUTGOING_QUOTE_STYLE};{KEPT_IN}\">{}</blockquote>",
        quoted.html
    ));
    for id in quoted.images {
        if !images.contains(&id) {
            images.push(id);
        }
    }
    Some(OutgoingHtml {
        html: outgoing_document(&inside, any_table),
        images,
    })
}

/// Render a plain-text body as safe HTML: escape, linkify, preserve wrapping.
pub fn text_to_html(text: &str) -> String {
    // A browser reads some of these as other characters.
    let plain = text.replace(
        |c: char| c.is_control() && !matches!(c, '\n' | '\r' | '\t'),
        "",
    );
    let escaped = plain
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    let linkified = linkify(&escaped);
    format!("<pre class=\"skim-plain\">{linkified}</pre>")
}

/// Where the first web address in escaped text is, from byte `from` on.
fn next_address(text: &str, from: usize) -> Option<std::ops::Range<usize>> {
    let mut at = from;
    loop {
        let start = at + text[at..].find("http")?;
        let tail = &text[start..];
        if !tail.starts_with("http://") && !tail.starts_with("https://") {
            at = start + 4;
            continue;
        }
        let end = tail
            .find(|c: char| {
                // Chinese is written without a space after an address.
                let chinese_mark = matches!(c, '\u{3000}'..='\u{303f}' | '\u{ff00}'..='\u{ffef}');
                c.is_whitespace() || c == '"' || c == '\'' || c == '<' || chinese_mark
            })
            .unwrap_or(tail.len());
        // The text is already escaped, so the `>` that closes
        // `<https://example.com>` reads `&gt;` here — and a hard space
        // after an address reads `&nbsp;`. Neither is part of the address.
        let end = ["&gt;", "&lt;", "&nbsp;"]
            .iter()
            .filter_map(|stop| tail[..end].find(stop))
            .min()
            .unwrap_or(end);
        let mut address = &tail[..end];
        // The `;` of an `&amp;` is not punctuation: without it the address
        // is read one way here and another in the window.
        while address.ends_with(['.', ',', ')', ']', ';']) && !address.ends_with("&amp;") {
            address = &address[..address.len() - 1];
        }
        return Some(start..start + address.len());
    }
}

fn linkify(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    link_pieces(&mut out, &[("", text)]);
    out
}

/// Write out stretches of escaped text, each with the tags before it, and
/// make the web addresses in them links. An address may run through several
/// stretches — part of it was made bold — and is then the same link in each.
fn link_pieces<T: AsRef<str>>(out: &mut String, pieces: &[(T, T)]) {
    let pieces = pieces
        .iter()
        .map(|(tags, text)| (tags.as_ref(), text.as_ref()));
    let whole: String = pieces.clone().map(|(_, text)| text).collect();
    let mut address = next_address(&whole, 0);
    let mut start = 0;
    for (tags, text) in pieces {
        out.push_str(tags);
        let end = start + text.len();
        let mut at = start;
        while let Some(found) = address.clone().filter(|a| a.start < end) {
            let (from, to) = (found.start.max(at), found.end.min(end));
            out.push_str(&whole[at..from]);
            if from < to {
                out.push_str(&format!(
                    "<a href=\"{}\" rel=\"noopener noreferrer\">{}</a>",
                    &whole[found.clone()],
                    &whole[from..to]
                ));
            }
            at = to;
            if found.end > end {
                break;
            }
            address = next_address(&whole, found.end);
        }
        out.push_str(&whole[at..end]);
        start = end;
    }
}

/// For tests of quoting: what a document says outside every `<blockquote>`,
/// as an HTML parser reads it — markup removed, quote blocks removed with all
/// they hold. Whatever of a quoted original turns up here got out of the
/// block it was put in.
#[cfg(test)]
pub(crate) fn outside_blockquotes(html: &str) -> String {
    ammonia::Builder::empty()
        .tag_attributes(HashMap::new())
        .clean_content_tags(["blockquote", "head", "style", "title", "script"].into())
        .clean(html)
        .to_string()
        .replace(['\r', '\n'], "")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_scripts_and_event_handlers() {
        let s = sanitize_email_html(
            "<p onclick=\"evil()\">hi<script>alert(1)</script></p><style>body{}</style>",
            1,
            true,
        );
        assert!(!s.html.contains("script"));
        assert!(!s.html.contains("onclick"));
        assert!(!s.html.contains("body{}"));
        assert!(s.html.contains("hi"));
    }

    #[test]
    fn blocks_remote_images_and_counts() {
        let s = sanitize_email_html(
            "<img src=\"https://tracker.example/x.png\"><img src=\"data:image/png;base64,AA==\">",
            1,
            false,
        );
        assert_eq!(s.blocked_images, 1);
        assert!(!s.html.contains("tracker.example"));
        assert!(s.html.contains("data:image/png"));
    }

    #[test]
    fn rewrites_cid_references() {
        let s = sanitize_email_html("<img src=\"cid:logo@corp\">", 42, false);
        assert_eq!(s.blocked_images, 0);
        assert!(s.html.contains("http://skim-cid.localhost/42/logo%40corp"));
    }

    #[test]
    fn style_filter_drops_dangerous_values() {
        assert_eq!(
            filter_style("color: red; background: url(https://x); position: absolute"),
            Some("color:red".to_string())
        );
        assert_eq!(filter_style("position: fixed"), None);
        // The browser reads each of these as a remote fetch.
        for hidden in [
            r"background:\75rl(https://x/t.png)",
            r"background:\75 rl(https://x/t.png)",
            "background:url/**/(https://x/t.png)",
            "background:image-set('https://x/i.png' 1x)",
            "background:-webkit-image-set('https://x/i.png' 1x)",
            "background:image('https://x/i.png')",
            "background:cross-fade(url(https://x), red)",
        ] {
            assert_eq!(filter_style(hidden), None, "{hidden}");
        }
        assert_eq!(
            filter_style("background: linear-gradient(rgb(1, 2, 3), #fff)"),
            Some("background:linear-gradient(rgb(1, 2, 3), #fff)".into())
        );
        assert_eq!(
            filter_style("width: calc((100% - 2px) / 2)"),
            Some("width:calc((100% - 2px) / 2)".into())
        );
    }

    #[test]
    fn style_filter_keeps_declaration_minus_important() {
        // `!important` is stripped, not the whole declaration — otherwise
        // `display:none !important` preheaders un-hide into a giant blank area.
        assert_eq!(
            filter_style("display: none !important"),
            Some("display:none".to_string())
        );
        assert_eq!(
            filter_style("color: red !important"),
            Some("color:red".to_string())
        );
    }

    /// Outlook's RTL paragraphs carry their direction only in the style.
    #[test]
    fn keeps_right_to_left_direction() {
        assert_eq!(
            filter_style("text-align:right;direction:rtl;unicode-bidi:embed"),
            Some("text-align:right;direction:rtl;unicode-bidi:embed".to_string())
        );
        let s = sanitize_email_html("<p dir=\"rtl\">سلام</p>", 1, false);
        assert!(s.html.contains("dir=\"rtl\""));
    }

    #[test]
    fn drops_bidi_overrides() {
        // An override shows the characters in an order other than the one
        // they are in — the classic way to dress one link up as another.
        assert_eq!(filter_style("unicode-bidi: bidi-override"), None);
        assert_eq!(filter_style("unicode-bidi: isolate-override"), None);
        assert_eq!(
            filter_style("direction: inherit; color: red"),
            Some("color:red".to_string())
        );
    }

    #[test]
    fn style_filter_rejects_viewport_relative_height() {
        // Viewport/percentage heights feed the iframe auto-height loop.
        assert_eq!(filter_style("height: 100vh"), None);
        assert_eq!(filter_style("height: 100%"), None);
        assert_eq!(
            filter_style("height: 40px"),
            Some("height:40px".to_string())
        );
    }

    #[test]
    fn preheader_stays_hidden() {
        let s = sanitize_email_html(
            "<div style=\"display: none !important; max-width: 0px; overflow: hidden;\">spacer</div>",
            1,
            true,
        );
        assert!(s.html.contains("display:none"));
    }

    #[test]
    fn javascript_links_removed() {
        let s = sanitize_email_html("<a href=\"javascript:alert(1)\">x</a>", 1, true);
        assert!(!s.html.contains("javascript"));
    }

    const SHOT: &str = "9f1c@skim.local";

    fn sent(html: &str) -> OutgoingHtml {
        outgoing_html(html, &[SHOT]).expect("something to send")
    }

    #[test]
    fn outgoing_html_keeps_what_the_composer_writes() {
        let out = sent(&format!(
            "Hi Kiya,<br>the line stopped here:<br><img src=\"cid:{SHOT}\" alt=\"\"><br>\
             <div>a block</div><p>a paragraph</p>a &lt; b &amp; c"
        ));
        assert!(
            out.html.contains("Hi Kiya,<br>the line stopped here:<br>"),
            "{}",
            out.html
        );
        assert!(
            out.html
                .contains(&format!("<img src=\"cid:{SHOT}\" alt=\"\"")),
            "{}",
            out.html
        );
        assert!(
            out.html.contains("<div>a block</div><p>a paragraph</p>"),
            "{}",
            out.html
        );
        assert!(out.html.contains("a &lt; b &amp; c"), "{}", out.html);
        assert_eq!(out.images, vec![SHOT.to_string()]);
        // A whole document, in UTF-8, with a default look.
        assert!(out.html.starts_with("<!DOCTYPE html>"), "{}", out.html);
        assert!(out.html.contains("charset=utf-8"), "{}", out.html);
        assert!(out.html.contains("font-family:"), "{}", out.html);
        assert!(
            out.html.trim_end().ends_with("</div></body></html>"),
            "{}",
            out.html
        );
    }

    #[test]
    fn outgoing_html_drops_everything_that_could_act_or_phone_home() {
        let out = sent(&format!(
            "before<script>alert(1)</script>\
             <img src=\"cid:{SHOT}\" onerror=\"alert(2)\" onload=\"x()\" class=\"c\" id=\"i\">\
             <img src=\"https://tracker.example/pixel.gif\">\
             <img src=\"http://tracker.example/p.png\" alt=\"t\">\
             <img src=\"//tracker.example/p.png\">\
             <img src=\"data:image/png;base64,AAAA\">\
             <img src=\"cid:someone-elses@other.host\">\
             <img src=\"http://skim-cid.localhost/draft/1/x\">\
             <img src=\"javascript:alert(3)\">\
             <img>\
             <a href=\"javascript:alert(4)\">click</a>\
             <a href=\"https://ok.example/\" onclick=\"evil()\">link</a>\
             <iframe src=\"https://evil.example/\">framed</iframe>\
             <form action=\"https://evil.example/\"><input name=\"q\"><button>go</button></form>\
             <style>body{{background:url(https://evil.example/s.png)}}</style>\
             <link rel=\"stylesheet\" href=\"https://evil.example/s.css\">\
             <p style=\"background:url(https://evil.example/b.png)\" onmouseover=\"x()\">styled</p>\
             <svg><script>alert(5)</script></svg><object data=\"x\"></object>\
             <b>bold</b> <i>it</i> <u>un</u> <s>st</s> <span style=\"color:red\">red</span>after"
        ));
        let html = &out.html;
        for gone in [
            "script",
            "alert",
            "onerror",
            "onload",
            "onclick",
            "onmouseover",
            "tracker.example",
            "evil.example",
            "data:image",
            "someone-elses",
            "skim-cid.localhost",
            "javascript",
            "<iframe",
            "framed",
            "<form",
            "<input",
            "<button",
            "<style",
            "<link",
            "url(",
            "<svg",
            "<object",
            "class=",
            "id=",
            "<table",
            "<td",
        ] {
            assert!(!html.contains(gone), "{gone} survived in {html}");
        }
        // The words stay, and so does the one image that is this draft's own.
        for kept in [
            "before",
            "click<a href=\"https://ok.example/\" rel=\"noopener noreferrer\">link</a>",
            "<p>styled</p>",
            "<b>bold</b> <i>it</i> <u>un</u> <s>st</s> <span style=\"color:red\">red</span>after",
        ] {
            assert!(html.contains(kept), "{kept} was lost from {html}");
        }
        assert_eq!(html.matches("<img").count(), 1, "{html}");
        assert_eq!(out.images, vec![SHOT.to_string()]);
    }

    #[test]
    fn outgoing_html_sends_each_shown_image_once_in_order() {
        let out = outgoing_html(
            "<img src=\"cid:b@x\"><img src=\"CID: a@x \"><img src=\"cid:b@x\"><img src=\"cid:c@x\">",
            &["a@x", "b@x", "deleted@x"],
        )
        .unwrap();
        assert_eq!(out.images, vec!["b@x".to_string(), "a@x".to_string()]);
        assert_eq!(out.html.matches("<img").count(), 3, "{}", out.html);
        assert!(out.html.contains("src=\"cid:a@x\""), "{}", out.html);
        // A draft with no images of its own shows none, whatever the HTML says.
        let none = outgoing_html("hello<img src=\"cid:a@x\">", &[]).unwrap();
        assert!(!none.html.contains("<img"), "{}", none.html);
        assert!(none.images.is_empty());
    }

    #[test]
    fn outgoing_html_keeps_typed_spacing_and_makes_addresses_clickable() {
        let out = sent(
            "Items:<br>  - one<br>\tindented<br>a  b   c<br>see https://example.com/a?x=1&amp;y=2  now<br>\
             &lt;https://example.com/b&gt;",
        );
        let html = &out.html;
        assert!(html.contains("<br>&nbsp;&nbsp;- one<br>"), "{html}");
        assert!(
            html.contains("<br>&nbsp;&nbsp;&nbsp;&nbsp;indented<br>"),
            "{html}"
        );
        assert!(html.contains("a &nbsp;b &nbsp;&nbsp;c"), "{html}");
        assert!(
            html.contains(
                "see <a href=\"https://example.com/a?x=1&amp;y=2\" rel=\"noopener noreferrer\">\
                 https://example.com/a?x=1&amp;y=2</a> &nbsp;now"
            ),
            "{html}"
        );
        assert!(
            html.contains("&lt;<a href=\"https://example.com/b\" rel=\"noopener noreferrer\">https://example.com/b</a>&gt;"),
            "{html}"
        );
    }

    #[test]
    fn outgoing_html_is_none_when_nothing_is_left_or_it_costs_too_much() {
        assert!(outgoing_html("", &[SHOT]).is_none());
        assert!(outgoing_html("  <script>alert(1)</script> ", &[SHOT]).is_none());
        assert!(outgoing_html("<img src=\"https://tracker.example/p.gif\">", &[SHOT]).is_none());
        assert!(outgoing_html(&"<div>".repeat(5000), &[SHOT]).is_none());
    }

    /// What the composer writes for a pasted table (lib/tableClean.ts): a
    /// header row with a fill, a merged cell, two lines in a cell, formatted
    /// words and two links.
    const TABLE: &str = "<table style=\"border-collapse:collapse\"><colgroup>\
        <col style=\"width:90pt\"><col style=\"width:48pt\"><col></colgroup><tbody>\
        <tr><th style=\"border:0.5pt solid #000000;background-color:#ffff00;color:black;\
        text-align:center;vertical-align:bottom;width:90pt;padding:3px 6px\">Item</th>\
        <td colspan=\"2\" style=\"border-top:1.5pt double #000000;border-right:thin dashed red;\
        background-color:#ddebf7;font-weight:bold;font-style:italic;\
        text-decoration:underline line-through;text-align:right;padding:3px 6px\">Qty &amp; unit</td></tr>\
        <tr><td rowspan=\"2\" style=\"border:1px solid #cccccc;vertical-align:top;padding:3px 6px\">\
        Outsole<br>GEL-KAYANO 31</td>\
        <td style=\"border:1px solid #cccccc;padding:3px 6px\"><b>1,200</b> <i>pair</i> \
        <u>net</u> <s>gross</s> <span style=\"color:#c00000;background-color:#ffff00\">late</span></td>\
        <td style=\"border:1px solid #cccccc;padding:3px 6px\">\
        <a href=\"https://example.com/po/4411?a=1&amp;b=2\">PO 4411</a> \
        <a href=\"mailto:kiya@asics.com\">Kiya</a></td></tr>\
        <tr><td style=\"border:1px solid #cccccc;padding:3px 6px\">x</td>\
        <td style=\"border:1px solid #cccccc;padding:3px 6px\"></td></tr></tbody></table>";

    #[test]
    fn outgoing_html_keeps_a_pasted_table() {
        let out = sent(&format!("Hi Kiya,<br>{TABLE}<br>Thanks"));
        let html = &out.html;
        for kept in [
            "Hi Kiya,<br><table style=\"border-collapse:collapse;font-family:",
            "<colgroup><col style=\"width:90pt\"><col style=\"width:48pt\"><col></colgroup><tbody><tr>",
            "<th style=\"border:0.5pt solid #000000;background-color:#ffff00;color:black;\
             text-align:center;vertical-align:bottom;width:90pt;padding:3px 6px\">Item</th>",
            "<td colspan=\"2\" style=\"border-top:1.5pt double #000000;border-right:thin dashed red;\
             background-color:#ddebf7;font-weight:bold;font-style:italic;\
             text-decoration:underline line-through;text-align:right;padding:3px 6px\">Qty &amp; unit</td>",
            "<td rowspan=\"2\" style=\"border:1px solid #cccccc;vertical-align:top;padding:3px 6px\">",
            "Outsole<br>GEL-KAYANO 31</td>",
            "<b>1,200</b> <i>pair</i> <u>net</u> <s>gross</s> \
             <span style=\"color:#c00000;background-color:#ffff00\">late</span>",
            "<a href=\"https://example.com/po/4411?a=1&amp;b=2\" rel=\"noopener noreferrer\">PO 4411</a>",
            "<a href=\"mailto:kiya@asics.com\" rel=\"noopener noreferrer\">Kiya</a>",
            "</tbody></table><br>Thanks</div></body></html>",
        ] {
            assert!(html.contains(kept), "{kept} was lost from {html}");
        }
        assert!(out.images.is_empty());
        // The message's font is said for the cells too, in the head and on
        // the table: not every mail program hands it down into a table.
        assert!(
            html.contains("</head>") && html.contains("<style>table,td,th{font-family:"),
            "{html}"
        );
        assert_eq!(html.matches("font-size:14px").count(), 3, "{html}");
        // Nothing in a table is padded with hard spaces or linked by us: its
        // cells lay the text out, and its links are its own.
        assert!(!html.contains("&nbsp;"), "{html}");
        assert_eq!(html.matches("<a ").count(), 2, "{html}");
        // A body without a table is wrapped exactly as it was before tables:
        // no style element, nothing else new.
        assert_eq!(
            sent("just words").html,
            "<!DOCTYPE html>\r\n<html><head><meta http-equiv=\"Content-Type\" \
             content=\"text/html; charset=utf-8\"></head>\r\n<body><div \
             style=\"font-family:'Segoe UI','Microsoft JhengHei','Microsoft YaHei',Arial,sans-serif;\
             font-size:14px\">just words</div></body></html>\r\n"
        );
    }

    #[test]
    fn outgoing_html_takes_everything_else_out_of_a_table() {
        let out = sent(
            "<table id=\"t\" class=\"grid\" border=\"1\" width=\"9999\" bgcolor=\"red\" \
             background=\"https://evil.example/bg.png\" onclick=\"alert(1)\" \
             style=\"position:fixed;top:0;behavior:url(https://evil.example/x.htc)\">\
             <caption>cap</caption>\
             <tr onmouseover=\"alert(2)\" style=\"background:url(https://evil.example/tr.png)\">\
             <td class=\"c\" id=\"i\" title=\"tip\" align=\"right\" height=\"900\" bgcolor=\"#ff0000\" \
             colspan=\"70000\" rowspan=\"-1\" onclick=\"alert(3)\">one\
             <script>alert(4)</script><style>td{background:url(https://evil.example/s.png)}</style>\
             <img src=\"https://evil.example/pixel.gif\"><img src=\"data:image/png;base64,AAAA\">\
             <img src=\"cid:not-mine@x\"><iframe src=\"https://evil.example/f\">framed</iframe>\
             <svg onload=\"alert(5)\"><script>alert(6)</script></svg>\
             <form action=\"https://evil.example/p\"><input value=\"v\"></form></td>\
             <td><a href=\"javascript:alert(7)\" onclick=\"alert(8)\">js</a> \
             <a href=\"data:text/html,x\">data</a> <a href=\"//evil.example/rel\">rel</a> \
             <a href=\"ftp://evil.example/f\">ftp</a> <a name=\"n\">anchor</a> \
             <a href=\"HTTPS://ok.example/\" target=\"_blank\" style=\"color:red\">ok</a> \
             <font color=\"red\" face=\"x\">font</font> <span class=\"s\" onclick=\"x()\">span</span></td></tr>\
             </table>",
        );
        let html = &out.html;
        for gone in [
            "script",
            "alert",
            "onclick",
            "onmouseover",
            "onload",
            "evil.example",
            "url(",
            "position",
            "behavior",
            "javascript",
            "data:",
            "ftp:",
            "not-mine",
            "<img",
            "<iframe",
            "framed",
            "<svg",
            "<form",
            "<input",
            "<font",
            "<caption",
            "class=",
            "id=",
            "title=",
            "align=",
            "height=",
            "width=",
            "border=",
            "bgcolor",
            "background=",
            "target=",
            "name=",
            "colspan",
            "rowspan",
            "color:red",
        ] {
            assert!(!html.contains(gone), "{gone} survived in {html}");
        }
        // The one style element is ours, in the head.
        assert_eq!(html.matches("<style").count(), 1, "{html}");
        for kept in [
            "<td>one",
            "<td>js data rel ftp anchor ",
            "<a href=\"HTTPS://ok.example/\" rel=\"noopener noreferrer\">ok</a>",
            "font <span>span</span></td>",
            "cap",
        ] {
            assert!(html.contains(kept), "{kept} was lost from {html}");
        }
    }

    #[test]
    fn table_styles_keep_only_what_a_table_may_say() {
        // Every declaration a pasted table is allowed.
        let fine = "border:0.5pt solid #000000;border-top:1px dashed red;border-right:thin dotted #abc;\
                    border-bottom:medium double rgb(1, 2, 3);border-left:none;background-color:#ffff00;\
                    color:rgba(0,0,0,0.5);font-weight:bold;font-style:italic;\
                    text-decoration:underline line-through;text-align:center;vertical-align:middle;\
                    width:48pt;padding:3px 6px";
        assert_eq!(table_style(fine).as_deref(), Some(fine));
        assert_eq!(
            table_style(" COLOR : Red ; Width:50% ;font-weight:700; padding: 0 .5em 1px 2pt ")
                .as_deref(),
            Some("color:red;width:50%;font-weight:700;padding:0 .5em 1px 2pt")
        );
        assert_eq!(
            table_style("width:1.5rem;padding:0.25em 1ex 2ch 3mm").as_deref(),
            Some("width:1.5rem;padding:0.25em 1ex 2ch 3mm")
        );

        // Each of these is dropped whole; the declaration beside it stays.
        for bad in [
            // loads something
            "background-color:url(https://evil.example/a.png)",
            "background:url(https://evil.example/a.png)",
            "background:#fff url(https://evil.example/a.png)",
            "background-image:url(https://evil.example/a.png)",
            "border:1px solid url(https://evil.example/a.png)",
            "color:image-set('https://evil.example/a.png' 1x)",
            "width:attr(data-x url)",
            "list-style:url(https://evil.example/a.png)",
            "-moz-binding:url(https://evil.example/x.xml#x)",
            "behavior:url(https://evil.example/x.htc)",
            // runs something
            "color:expression(alert(1))",
            "width:expression(alert(1))",
            "width:EXPRESSION(alert(1))",
            // the same, hidden from a substring check
            r"color:\75rl(https://evil.example/a.png)",
            r"border:1px solid \75 rl(https://evil.example/a.png)",
            r"color:\72 ed",
            r"wid\74h:10px",
            "color:url/**/(https://evil.example/a.png)",
            "color:red/* comment */",
            "color:/**/red",
            "col/**/or:red",
            "@import url(https://evil.example/a.css)",
            "@import 'https://evil.example/a.css'",
            "color:@import",
            "color:red !important",
            "color:\"red\"",
            "color:'red'",
            "color:var(--x)",
            "width:calc(100% - 1px)",
            "color:rgb(url(x))",
            "color:rgb(1,2)",
            // moves, hides or resizes what is around it
            "position:fixed",
            "position:absolute;top:0;left:0",
            "display:none",
            "float:left",
            "z-index:9999",
            "margin:-100px",
            "height:9999px",
            "min-width:9999px",
            "opacity:0",
            "visibility:hidden",
            "overflow:hidden",
            "white-space:nowrap",
            "line-height:0",
            "transform:scale(100)",
            // not the message's own look
            "font-family:Comic Sans MS",
            "font-size:72px",
            "font:72px serif",
            // right property, wrong value
            "width:1e9px",
            "width:10",
            "width:-10px",
            "width:10px 20px",
            "padding:1px 2px 3px 4px 5px",
            "border:1px solid red red",
            "font-weight:1000",
            "text-align:-webkit-center",
            "vertical-align:-9999px",
            "color:#12345",
            "color:rgb(１,２,３)",
            "color:",
            "color",
        ] {
            assert_eq!(
                table_style(&format!("{bad};text-align:left")).as_deref(),
                Some("text-align:left"),
                "{bad}"
            );
            assert_eq!(table_style(bad), None, "{bad}");
        }

        assert_eq!(
            table_style("color:red;@import url(https://evil.example/a.css);}td{color:blue")
                .as_deref(),
            Some("color:red")
        );

        // And through the whole cleaner, on each element that may carry one.
        let out = sent(
            "<table><colgroup><col style=\"width:48pt;position:fixed\"></colgroup><tr>\
             <td style=\"color:red;background:url(https://evil.example/a.png);position:absolute\">a\
             <span style=\"color:expression(alert(1));background-color:#ffff00\">b</span></td>\
             <th style=\"border:1px solid \\75rl(x);padding:3px 6px\">c</th>\
             <td style=\"background-color:url(x)\">d</td></tr></table>",
        );
        let html = &out.html;
        for kept in [
            "<col style=\"width:48pt\">",
            "<td style=\"color:red\">a",
            "<span style=\"background-color:#ffff00\">b</span>",
            "<th style=\"padding:3px 6px\">c</th>",
            "<td>d</td>",
        ] {
            assert!(html.contains(kept), "{kept} was lost from {html}");
        }
        for gone in ["url(", "expression", "position", "evil.example", "\\"] {
            assert!(!html.contains(gone), "{gone} survived in {html}");
        }
    }

    #[test]
    fn outgoing_html_keeps_the_look_of_typed_text() {
        let out = sent(
            "say <b>out</b>, <span style=\"color:#d00000;position:fixed\">red</span>  x<br>\
             <u> a </u> b<i>i</i><s>s</s> \
             <a href=\"https://ok.example/out\" onclick=\"x()\">link  out</a> \
             <a href=\"javascript:x()\">no link</a> <b>https://ok.example/b</b> \
             <font color=\"red\" size=\"7\">font</font><big>big</big>\
             <b><table><tr><td><b>in</b></td><td>2</td></tr></table></b> <i>after</i>",
        );
        let html = &out.html;
        for kept in [
            "say <b>out</b>, <span style=\"color:#d00000\">red</span> &nbsp;x<br>",
            "<u>&nbsp;a </u>&nbsp;b<i>i</i><s>s</s> ",
            "<a href=\"https://ok.example/out\" rel=\"noopener noreferrer\">link &nbsp;out</a>",
            " no link ",
            "<b><a href=\"https://ok.example/b\" rel=\"noopener noreferrer\">https://ok.example/b</a></b>",
            "fontbig",
            "<td><b>in</b></td>",
            "<i>after</i>",
        ] {
            assert!(html.contains(kept), "{kept} was lost from {html}");
        }
        for gone in ["position", "javascript", "onclick", "<font", "size="] {
            assert!(!html.contains(gone), "{gone} survived in {html}");
        }
        assert_eq!(html.matches("<b>").count(), html.matches("</b>").count());

        // An address made bold in part is one address, and one link.
        let out =
            sent("go https://ok.example/<b>pa<i>th</i></b>, or <b>x</b>https://b.example. end");
        let open = "<a href=\"https://ok.example/path\" rel=\"noopener noreferrer\">";
        assert!(
            out.html.contains(&format!(
                "go {open}https://ok.example/</a><b>{open}pa</a><i>{open}th</a></i></b>, or \
                 <b>x</b><a href=\"https://b.example\" rel=\"noopener noreferrer\">https://b.example</a>. end"
            )),
            "{}",
            out.html
        );
    }

    #[test]
    fn outgoing_html_links_an_address_in_a_cell_once() {
        let out = sent(
            "see https://example.com/out  now<br>\
             <table>\n  <tr>\n    <td>a  b   c</td>\n    \
             <td><a href=\"https://example.com/a\">https://example.com/a</a></td>\n    \
             <td>plain https://example.com/b.</td>\n    \
             <td><a href=\"https://example.com/c\"><b>https://example.com/c</b> c</a> https://example.com/d</td>\n  \
             </tr>\n</table>\n  after  it",
        );
        let html = &out.html;
        // Outside the table: as typed text always was.
        assert!(
            html.contains(
                "see <a href=\"https://example.com/out\" rel=\"noopener noreferrer\">\
                 https://example.com/out</a> &nbsp;now<br>"
            ),
            "{html}"
        );
        // A link that is one already is left exactly as it is.
        assert!(
            html.contains(
                "<td><a href=\"https://example.com/a\" rel=\"noopener noreferrer\">\
                 https://example.com/a</a></td>"
            ),
            "{html}"
        );
        assert!(
            html.contains(
                "<a href=\"https://example.com/c\" rel=\"noopener noreferrer\">\
                 <b>https://example.com/c</b> c</a> \
                 <a href=\"https://example.com/d\" rel=\"noopener noreferrer\">https://example.com/d</a>"
            ),
            "{html}"
        );
        // A bare address in a cell becomes one, once.
        assert!(
            html.contains(
                "<td>plain <a href=\"https://example.com/b\" rel=\"noopener noreferrer\">\
                 https://example.com/b</a>.</td>"
            ),
            "{html}"
        );
        for (address, times) in [("/out", 2), ("/a", 2), ("/b", 2), ("/c", 2), ("/d", 2)] {
            assert_eq!(
                html.matches(&format!("https://example.com{address}"))
                    .count(),
                times,
                "{address} in {html}"
            );
        }
        assert_eq!(html.matches("<a ").count(), 5, "{html}");
        assert_eq!(html.matches("</a>").count(), 5, "{html}");
        // Spaces in and between cells are left to the table.
        assert!(html.contains("<td>a  b   c</td>"), "{html}");
        let table = &html[html.find("<table").unwrap()..html.find("</table>").unwrap()];
        assert!(!table.contains("&nbsp;"), "{table}");
        // After it, typed spacing is kept again.
        assert!(html.contains("after &nbsp;it"), "{html}");
    }

    #[test]
    fn outgoing_html_carries_a_table_and_an_image_together() {
        let out = sent(&format!(
            "see:<br><img src=\"cid:{SHOT}\" alt=\"\"><br>{TABLE}\
             <table><tr><td><img src=\"cid:{SHOT}\"><img src=\"https://tracker.example/p.gif\">in a cell</td>\
             <td>2</td></tr></table>"
        ));
        assert_eq!(out.images, vec![SHOT.to_string()]);
        assert_eq!(out.html.matches("<table").count(), 2, "{}", out.html);
        assert_eq!(out.html.matches("<img").count(), 2, "{}", out.html);
        assert!(!out.html.contains("tracker.example"), "{}", out.html);
        // A table with nothing to read in it is nothing to send as HTML.
        assert!(outgoing_html("<table><tr><td></td><td> </td></tr></table>", &[SHOT]).is_none());
    }

    #[test]
    fn an_address_in_angle_brackets_links_to_the_address_alone() {
        let html = text_to_html("see <https://example.com/a> and https://example.com/b\u{a0}ok");
        assert!(
            html.contains("&lt;<a href=\"https://example.com/a\" rel=\"noopener noreferrer\">https://example.com/a</a>&gt;"),
            "{html}"
        );
        assert!(html.contains("<a href=\"https://example.com/b\""), "{html}");
    }

    #[test]
    fn plain_text_is_escaped_and_linkified() {
        let html = text_to_html("see <b> https://example.com/a.");
        assert!(html.contains("&lt;b&gt;"));
        assert!(html.contains("<a href=\"https://example.com/a\""));
    }

    // ---- Quoting the original of a reply or forward (stage 3) ----

    /// The content id the quoted original's logo gets on the draft.
    const LOGO: &str = "0123456789abcdef0123456789abcdef@skim.local";

    fn renamed(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(named, own)| (named.to_string(), own.to_string()))
            .collect()
    }

    /// A message the way a mail program writes one: fonts, colour, a table
    /// with a merged cell, a link, a list.
    const ORIGINAL: &str = "<div style=\"font-family:Calibri;font-size:11pt\">\
        <p>Dear Alex,</p><p>Schedule <b>confirmed</b>, <font color=\"#c00000\">ship by Friday</font>, \
        <span style=\"background-color:#ffff00\">see below</span>:</p>\
        <table border=\"1\" cellpadding=\"4\" style=\"border-collapse:collapse\">\
        <tr><th colspan=\"2\" bgcolor=\"#dddddd\">PO 4411</th></tr>\
        <tr><td style=\"border:1px solid #000\">Outsole</td><td align=\"right\">1,200</td></tr></table>\
        <ul><li>one</li><li><a href=\"https://example.com/po/4411\" title=\"PO\">the order</a></li></ul>\
        <blockquote>earlier mail</blockquote></div>";

    #[test]
    fn a_quote_is_cleaned_by_the_rules_mail_is_read_under() {
        // Without a picture in it, the quote of a message is letter for
        // letter what the reading pane shows of it.
        for html in [
            ORIGINAL,
            "<p onclick=\"evil()\" class=\"x\" id=\"y\">hi<script>alert(1)</script></p><style>p{color:red}</style>",
            "<a href=\"javascript:alert(1)\">a</a><a href=\"data:text/html,x\">b</a><a href=\"mailto:a@b.c\">c</a>",
            "<div style=\"position:fixed;color:red;background:url(https://x/t.png)\">styled</div>",
            "<form action=\"https://evil.example\"><input name=\"q\">in a form</form>",
            "<h1>Title</h1><pre>a  b\n c</pre><center>mid</center><hr>",
        ] {
            let quote = quote_html(html, &HashMap::new()).expect("something to quote");
            assert_eq!(quote.html, sanitize_email_html(html, 1, true).html, "{html}");
            assert!(quote.images.is_empty());
        }
        let quote = quote_html(ORIGINAL, &HashMap::new()).unwrap();
        for kept in [
            "<b>confirmed</b>",
            "<font color=\"#c00000\">ship by Friday</font>",
            "<span style=\"background-color:#ffff00\">see below</span>",
            "<table border=\"1\" cellpadding=\"4\" style=\"border-collapse:collapse\">",
            "<th colspan=\"2\" bgcolor=\"#dddddd\">PO 4411</th>",
            "<td style=\"border:1px solid #000\">Outsole</td>",
            "<td align=\"right\">1,200</td>",
            "<li>one</li>",
            "<a href=\"https://example.com/po/4411\" title=\"PO\" rel=\"noopener noreferrer\">the order</a>",
            "<blockquote>earlier mail</blockquote>",
            "font-family:Calibri;font-size:11pt",
        ] {
            assert!(quote.html.contains(kept), "{kept} in {}", quote.html);
        }
    }

    #[test]
    fn a_quote_takes_the_originals_own_pictures_and_no_others() {
        let html = "<p>Logo:</p><img src=\"cid:Logo@CORP.example\" alt=\"Acme\" width=\"120\" height=\"40\">\
            <img src=\"https://tracker.example/open.gif?u=42\" width=\"1\" height=\"1\">\
            <img src=\"http://cdn.example/banner.png\">\
            <img src=\"data:image/png;base64,iVBORw0KGgo=\">\
            <img src=\"cid:not-in-this-mail\">\
            <img src=\"file:///c:/secret.png\"><img src=\"//cdn.example/x.png\"><img alt=\"no source\">\
            <p>again <img src=\" CID:logo@corp.EXAMPLE \"> and a chart <img src=\"cid:chart\"></p>";
        let quote = quote_html(
            html,
            &renamed(&[("logo@corp.example", LOGO), ("Chart", "c2@skim.local")]),
        )
        .unwrap();
        // The original's pictures point at the ids they were given here,
        // however the HTML spelled the old ones.
        assert_eq!(
            quote.images,
            vec![LOGO.to_string(), "c2@skim.local".to_string()],
            "{}",
            quote.html
        );
        assert!(
            quote.html.contains(&format!(
                "<img src=\"cid:{LOGO}\" alt=\"Acme\" width=\"120\" height=\"40\">"
            )),
            "{}",
            quote.html
        );
        assert_eq!(quote.html.matches("<img").count(), 3, "{}", quote.html);
        assert_eq!(quote.html.matches(&format!("cid:{LOGO}")).count(), 2);
        // Nothing of the other pictures is left: not the address, not the tag.
        for gone in [
            "tracker.example",
            "cdn.example",
            "data:",
            "base64",
            "not-in-this-mail",
            "file:",
            "corp.example",
            "CORP",
            "no source",
            "src=\"\"",
        ] {
            assert!(!quote.html.contains(gone), "{gone} in {}", quote.html);
        }
        // With no pictures known, none stay — and the words still do.
        let bare = quote_html(html, &HashMap::new()).unwrap();
        assert!(!bare.html.contains("<img"), "{}", bare.html);
        assert!(bare.images.is_empty());
        assert!(bare.html.contains("<p>Logo:</p>"), "{}", bare.html);
    }

    /// Everything a hostile original could try to bring into a message sent
    /// under the user's name.
    const HOSTILE: &str = "<p onclick=\"steal()\" onmouseover=\"x()\">words</p>\
        <script>alert(1)</script><SCRIPT SRC=\"https://evil.example/x.js\"></SCRIPT>\
        <style>@import url(https://evil.example/x.css);p{background:url(https://evil.example/t.png)}</style>\
        <link rel=\"stylesheet\" href=\"https://evil.example/x.css\">\
        <meta http-equiv=\"refresh\" content=\"0;url=https://evil.example\">\
        <base href=\"https://evil.example/\">\
        <a href=\"javascript:alert(1)\">js</a><a href=\"JaVaScRiPt:alert(1)\">js2</a>\
        <a href=\"data:text/html;base64,PHNjcmlwdD4=\">data</a><a href=\"vbscript:x\">vb</a>\
        <a href=\"https://ok.example/\" onclick=\"x()\" target=\"_top\">ok</a>\
        <form action=\"https://evil.example/post\" method=\"post\"><input type=\"password\" name=\"p\">\
        <button formaction=\"https://evil.example\">go</button><textarea>t</textarea><select><option>o</option></select></form>\
        <iframe src=\"https://evil.example/\"></iframe><iframe srcdoc=\"&lt;script&gt;alert(1)&lt;/script&gt;\"></iframe>\
        <object data=\"https://evil.example/x.swf\"></object><embed src=\"https://evil.example/x.swf\">\
        <svg onload=\"alert(1)\"><image href=\"https://evil.example/t.png\"/><script>alert(2)</script></svg>\
        <math><mi xlink:href=\"javascript:alert(1)\">m</mi></math>\
        <video src=\"https://evil.example/v.mp4\" poster=\"https://evil.example/p.png\"></video>\
        <audio src=\"https://evil.example/a.mp3\"></audio>\
        <img src=\"https://evil.example/pixel.gif\" onerror=\"alert(1)\" srcset=\"https://evil.example/2x.png 2x\">\
        <img src=\"x\" onerror=\"alert(1)\"><img src=\"cid:someone-elses\"><img src=\"javascript:alert(1)\">\
        <div style=\"background-image:url(https://evil.example/bg.png);behavior:url(x.htc);\
        width:expression(alert(1));position:fixed;top:0\">styled</div>\
        <table background=\"https://evil.example/bg.png\"><tr><td background=\"https://evil.example/c.png\">cell</td></tr></table>\
        <body background=\"https://evil.example/b.png\" onload=\"alert(1)\">\
        <div id=\"clobber\" class=\"c\" name=\"n\" contenteditable=\"true\" data-x=\"1\">attrs</div>";

    /// What must not be in anything that is sent or shown.
    const NEVER: &[&str] = &[
        "<script",
        "</script",
        "alert(",
        "steal(",
        "onclick",
        "onmouseover",
        "onerror",
        "onload",
        "javascript:",
        "vbscript:",
        "data:",
        "evil.example",
        "<style",
        "<link",
        "<meta http-equiv=\"refresh\"",
        "<base",
        "<form",
        "<input",
        "<button",
        "<textarea",
        "<select",
        "<iframe",
        "srcdoc",
        "<object",
        "<embed",
        "<svg",
        "<math",
        "<video",
        "<audio",
        "srcset",
        "someone-elses",
        "url(",
        "expression(",
        "behavior",
        "position",
        "background=",
        "contenteditable",
        "clobber",
        "target=",
        "@import",
    ];

    #[test]
    fn a_quote_cannot_act_load_or_point_anywhere_it_should_not() {
        let quote = quote_html(HOSTILE, &renamed(&[("logo", LOGO)])).unwrap();
        let lower = quote.html.to_lowercase();
        for never in NEVER {
            assert!(
                !lower.contains(&never.to_lowercase()),
                "{never} in {}",
                quote.html
            );
        }
        assert!(!lower.contains("<img"), "{}", quote.html);
        assert!(quote.images.is_empty());
        // The harmless parts are still there.
        for kept in ["words", "styled", "cell", "attrs"] {
            assert!(quote.html.contains(kept), "{kept} in {}", quote.html);
        }
        assert!(
            quote
                .html
                .contains("<a href=\"https://ok.example/\" rel=\"noopener noreferrer\">ok</a>"),
            "{}",
            quote.html
        );
    }

    #[test]
    fn a_quote_is_none_when_nothing_is_left_or_it_costs_too_much() {
        for nothing in [
            "",
            "   ",
            "<script>alert(1)</script>",
            "<style>p{}</style><div> </div>",
            "<img src=\"https://tracker.example/p.gif\">",
            "<img src=\"cid:unknown\"><br>",
        ] {
            assert!(
                quote_html(nothing, &HashMap::new()).is_none(),
                "{nothing:?}"
            );
        }
        // An image alone is something to quote.
        let only = quote_html("<img src=\"cid:logo\">", &renamed(&[("logo", LOGO)])).unwrap();
        assert_eq!(only.images, vec![LOGO.to_string()]);
        // The nesting html_budget refuses to parse.
        let deep = "<div>".repeat(4000) + "words";
        assert!(quote_html(&deep, &HashMap::new()).is_none());
    }

    #[test]
    fn a_stored_quote_is_cleaned_again_whatever_it_holds() {
        // What is on the draft was cleaned when it was made. Run again on a
        // row that says otherwise, the cleaner trusts none of it.
        let own = renamed(&[(LOGO, LOGO)]);
        let stored = format!(
            "<p>ok</p><img src=\"cid:{LOGO}\"><img src=\"cid:other@skim.local\">\
             <img src=\"https://tracker.example/p.gif\">{HOSTILE}"
        );
        let quote = quote_html(&stored, &own).unwrap();
        assert_eq!(quote.images, vec![LOGO.to_string()]);
        assert_eq!(quote.html.matches("<img").count(), 1, "{}", quote.html);
        let lower = quote.html.to_lowercase();
        for never in NEVER {
            assert!(
                !lower.contains(&never.to_lowercase()),
                "{never} in {}",
                quote.html
            );
        }
        assert!(!lower.contains("other@skim.local") && !lower.contains("tracker"));
        // And cleaning what was already clean changes nothing.
        let once = quote_html(ORIGINAL, &HashMap::new()).unwrap().html;
        assert_eq!(quote_html(&once, &HashMap::new()).unwrap().html, once);
        let with_image = quote_html(&format!("<p>x</p><img src=\"cid:{LOGO}\" alt=\"\">"), &own)
            .unwrap()
            .html;
        assert_eq!(quote_html(&with_image, &own).unwrap().html, with_image);
    }

    #[test]
    fn an_image_id_that_is_not_one_of_ours_is_not_written_by_hand() {
        // Content ids are made here and are plain. Should one ever not be,
        // the picture goes rather than its id into a tag.
        let odd = renamed(&[("logo", "a b\"><script>@skim.local"), ("ok", LOGO)]);
        let quote = quote_html("<img src=\"cid:logo\"><img src=\"cid:ok\">words", &odd).unwrap();
        assert_eq!(quote.images, vec![LOGO.to_string()]);
        assert_eq!(quote.html.matches("<img").count(), 1, "{}", quote.html);
        assert!(!quote.html.contains("script"), "{}", quote.html);
    }

    #[test]
    fn the_composer_is_shown_a_quote_through_the_drafts_own_image_address() {
        let stored = format!(
            "<p>Logo:</p><img src=\"cid:{LOGO}\" alt=\"Acme\"><img src=\"cid:other@skim.local\">\
             <img src=\"https://tracker.example/p.gif\"><script>alert(1)</script>"
        );
        let shown = quote_for_display(&stored, &[LOGO], 7).unwrap();
        assert_eq!(
            shown,
            format!(
                "<p>Logo:</p><img src=\"http://skim-cid.localhost/draft/7/{}\" alt=\"Acme\">",
                LOGO.replace('@', "%40")
            )
        );
        assert!(quote_for_display("<script>x</script>", &[LOGO], 7).is_none());
    }

    #[test]
    fn text_is_written_as_the_composer_writes_it() {
        // The mirror of `partsToHtml` in src/lib/bodyHtml.ts.
        assert_eq!(
            text_as_html("a < b & c > d\n\n\"q\" 'q'\n> quoted"),
            "a &lt; b &amp; c &gt; d<br><br>\"q\" 'q'<br>&gt; quoted"
        );
        assert_eq!(text_as_html(""), "");
    }

    const HEAD: &str = "On 2026-12-23 09:14, Kiya <kiya@asics.com> wrote:";

    #[test]
    fn a_reply_puts_the_body_the_head_line_and_the_quote_in_a_block() {
        let out = outgoing_html_quoting(
            None,
            "Hi Kiya,\n  1. noted\nsee https://example.com/a & <b>\n\n-- \nAlex",
            &[],
            HEAD,
            "<p>Schedule <b>confirmed</b>.</p>",
        )
        .unwrap();
        assert_eq!(
            out.html,
            format!(
                "<!DOCTYPE html>\r\n<html><head><meta http-equiv=\"Content-Type\" \
                 content=\"text/html; charset=utf-8\"></head>\r\n<body>\
                 <div style=\"{OUTGOING_FONT}\">Hi Kiya,<br>&nbsp;&nbsp;1. noted<br>\
                 see <a href=\"https://example.com/a\" rel=\"noopener noreferrer\">https://example.com/a</a> \
                 &amp; &lt;b&gt;<br><br>-- <br>Alex</div>\
                 <div style=\"{OUTGOING_FONT}\"><br>On 2026-12-23 09:14, Kiya &lt;kiya@asics.com&gt; wrote:</div>\
                 <blockquote style=\"margin:0 0 0 0.8ex;border-left:1px solid #cccccc;padding-left:1ex;{OUTGOING_FONT};{KEPT_IN}\">\
                 <p>Schedule <b>confirmed</b>.</p></blockquote></body></html>\r\n"
            )
        );
        assert!(out.images.is_empty());

        // Nothing typed (a bare forward): the head line and the quote.
        for blank in ["", "\n\n", "   "] {
            let bare = outgoing_html_quoting(None, blank, &[], HEAD, "<p>x</p>").unwrap();
            assert!(
                bare.html.contains(&format!(
                    "<body><div style=\"{OUTGOING_FONT}\">On 2026-12-23 09:14, Kiya &lt;kiya@asics.com&gt; wrote:</div><blockquote"
                )),
                "{}",
                bare.html
            );
        }
        // A quote with nothing in it is no quote: the caller sends without.
        assert!(outgoing_html_quoting(None, "hi", &[], HEAD, "<script>x</script>").is_none());
        assert!(outgoing_html_quoting(None, "hi", &[], HEAD, "").is_none());
    }

    #[test]
    fn a_reply_shows_the_bodys_pictures_and_the_quotes() {
        let body = format!("see:<br><img src=\"cid:{SHOT}\" alt=\"\"><br>{TABLE}");
        let quote = format!(
            "<p>Logo <img src=\"cid:{LOGO}\"></p><img src=\"cid:{SHOT}\"><img src=\"cid:gone@skim.local\">\
             <table><tr><td>q</td></tr></table>"
        );
        let out =
            outgoing_html_quoting(Some(&body), "see:\n", &[SHOT, LOGO], HEAD, &quote).unwrap();
        // The body's first, then the quote's, each once.
        assert_eq!(out.images, vec![SHOT.to_string(), LOGO.to_string()]);
        let (own, quoted) = out.html.split_once("<blockquote").unwrap();
        // The body went through the composer's own narrow cleaning …
        assert!(
            own.contains(&format!("see:<br><img src=\"cid:{SHOT}\"")),
            "{own}"
        );
        assert!(
            own.contains(&format!("<table style=\"{OUTGOING_TABLE_STYLE}\">")),
            "{own}"
        );
        // … and the quote through the reader's: its table is left as it came.
        assert!(
            quoted.contains("<table><tbody><tr><td>q</td></tr></tbody></table>"),
            "{quoted}"
        );
        assert!(
            quoted.contains(&format!("<img src=\"cid:{LOGO}\">")),
            "{quoted}"
        );
        assert!(!quoted.contains("gone@skim.local"), "{quoted}");
        // A table anywhere in the message: the font is said for cells too.
        assert!(out.html.contains("<style>table,td,th{"), "{}", out.html);
        let plain =
            outgoing_html_quoting(None, "hi", &[], HEAD, "<table><tr><td>q</td></tr></table>")
                .unwrap();
        assert!(plain.html.contains("<style>table,td,th{"), "{}", plain.html);
        let none = outgoing_html_quoting(None, "hi", &[], HEAD, "<p>q</p>").unwrap();
        assert!(!none.html.contains("<style"), "{}", none.html);

        // A body whose HTML holds nothing to show is sent from its text.
        let empty =
            outgoing_html_quoting(Some("<script>x</script>"), "typed", &[], HEAD, "<p>q</p>")
                .unwrap();
        assert!(
            empty
                .html
                .contains(&format!("<div style=\"{OUTGOING_FONT}\">typed</div>")),
            "{}",
            empty.html
        );
    }

    #[test]
    fn the_head_line_is_text_whatever_a_sender_calls_themselves() {
        let out = outgoing_html_quoting(
            None,
            "hi",
            &[],
            "On 2026-12-23 09:14, \"><script>alert(1)</script><img src=x onerror=alert(2)> </div></body> <a@b.c> wrote:",
            "<p>q</p>",
        )
        .unwrap();
        assert!(!out.html.contains("<script"), "{}", out.html);
        assert!(!out.html.contains("<img"), "{}", out.html);
        assert!(
            out.html.contains(
                "&quot;&gt;&lt;script&gt;alert(1)&lt;/script&gt;&lt;img src=x onerror=alert(2)&gt; \
                 &lt;/div&gt;&lt;/body&gt; &lt;a@b.c&gt; wrote:</div><blockquote"
            ),
            "{}",
            out.html
        );
        assert_eq!(out.html.matches("</body>").count(), 1);
    }

    /// Originals written to end the block they are quoted in, each with a
    /// word after the attempt that must stay inside.
    pub(crate) const BREAKOUTS: &[&str] = &[
        "</blockquote>ESCAPED",
        "</blockquote></blockquote></blockquote>ESCAPED",
        "<blockquote>a</blockquote></blockquote>ESCAPED",
        "</div></blockquote></div>ESCAPED",
        "</body></html>ESCAPED",
        "</body></html><html><body>ESCAPED",
        "<p>unclosed <b>bold <i>italic <div>block <table><tr><td>cell ESCAPED",
        "<table><tr><td></blockquote>ESCAPED</td></tr></table>",
        "<table></blockquote>ESCAPED",
        "<table><blockquote></table></blockquote>ESCAPED",
        "<ul><li></blockquote>ESCAPED",
        "<!-- </blockquote> -->ESCAPED<!-- ",
        "<!--></blockquote>ESCAPED-->",
        "<![CDATA[</blockquote>]]>ESCAPED",
        "<![CDATA[ ]]></blockquote>ESCAPED",
        "<p title=\"</blockquote>ESCAPED\">x</p>ESCAPED",
        "<a href=\"https://x.example/\"></blockquote>\">ESCAPED</a>",
        "<img alt=\"</blockquote>ESCAPED\" src=\"cid:logo\">",
        "<select><blockquote></select></blockquote>ESCAPED",
        "<textarea></blockquote>ESCAPED</textarea></blockquote>ESCAPED",
        "<xmp></blockquote>ESCAPED</xmp></blockquote>ESCAPED",
        "<plaintext></blockquote>ESCAPED",
        "<noscript></blockquote>ESCAPED</noscript></blockquote>ESCAPED",
        "<template></blockquote>ESCAPED</template></blockquote>ESCAPED",
        "<svg><foreignObject></blockquote>ESCAPED</foreignObject></svg></blockquote>ESCAPED",
        "<math><mtext></blockquote>ESCAPED</mtext></math></blockquote>ESCAPED",
        "<style></blockquote>ESCAPED</style></blockquote>ESCAPED",
        "<script></blockquote>ESCAPED</script></blockquote>ESCAPED",
        "<title></blockquote>ESCAPED</title></blockquote>ESCAPED",
        "<p><blockquote><p></blockquote></p></blockquote>ESCAPED",
        "<b><blockquote></b></blockquote>ESCAPED",
        "<a><blockquote><a></blockquote></a></blockquote>ESCAPED",
        "<object><blockquote></object></blockquote>ESCAPED",
        "<frameset></blockquote>ESCAPED</frameset></blockquote>ESCAPED",
        "&lt;/blockquote&gt;ESCAPED",
        "<\0/blockquote>ESCAPED</\0blockquote>",
        "</blockquote\n>ESCAPED",
        "</BLOCKQUOTE >ESCAPED",
        "</blockquote/>ESCAPED",
    ];

    #[test]
    fn nothing_an_original_holds_gets_out_of_the_block_it_is_quoted_in() {
        // The check itself: words after a block that did end are seen.
        assert_eq!(
            outside_blockquotes("<blockquote>in</blockquote>ESCAPED<blockquote>in</blockquote>"),
            "ESCAPED"
        );
        let own = [LOGO];
        let mut tried = 0;
        for attempt in BREAKOUTS {
            // As made from the original, and as sent from what was stored.
            let stored = quote_html(attempt, &renamed(&[("logo", LOGO)]))
                .unwrap_or_else(|| panic!("nothing to quote in {attempt:?}"));
            for quote in [stored.html.as_str(), attempt] {
                let Some(out) = outgoing_html_quoting(None, "MINE", &own, HEAD, quote) else {
                    continue;
                };
                tried += 1;
                // Read back by an HTML parser, the user's words and the head
                // line are outside the quote block; nothing else is.
                let outside = outside_blockquotes(&out.html);
                assert_eq!(
                    outside, "MINEOn 2026-12-23 09:14, Kiya &lt;kiya@asics.com&gt; wrote:",
                    "{attempt:?} → {}",
                    out.html
                );
                // The block is opened once at the top and closed last.
                assert!(
                    out.html.ends_with("</blockquote></body></html>\r\n"),
                    "{attempt:?} → {}",
                    out.html
                );
                assert_eq!(
                    out.html.matches("<blockquote").count(),
                    out.html.matches("</blockquote>").count(),
                    "{attempt:?} → {}",
                    out.html
                );
                assert_eq!(out.html.matches("<body").count(), 1, "{attempt:?}");
                assert_eq!(out.html.matches("</body>").count(), 1, "{attempt:?}");
                assert_eq!(out.html.matches("</html>").count(), 1, "{attempt:?}");
                assert!(
                    !out.html.contains("<!--") && !out.html.contains("CDATA"),
                    "{attempt:?}"
                );
                // The same holds once this app has cleaned it as mail it received.
                let read = sanitize_email_html(&out.html, 1, false).html;
                assert_eq!(outside_blockquotes(&read), outside, "{attempt:?} → {read}");
            }
        }
        assert!(tried >= BREAKOUTS.len(), "{tried}");
    }

    #[test]
    fn nesting_too_deep_to_parse_is_not_quoted_as_html() {
        let deep = "<blockquote>".repeat(5000) + "ESCAPED";
        assert!(quote_html(&deep, &HashMap::new()).is_none());
        assert!(outgoing_html_quoting(None, "MINE", &[], HEAD, &deep).is_none());
        // Deep, but within what the parser takes: quoted, and closed.
        let nested = "<blockquote>".repeat(200) + "inside";
        let out = outgoing_html_quoting(None, "MINE", &[], HEAD, &nested).unwrap();
        assert_eq!(out.html.matches("<blockquote").count(), 201);
        assert_eq!(out.html.matches("</blockquote>").count(), 201);
        assert!(!outside_blockquotes(&out.html).contains("inside"));
    }

    #[test]
    fn what_the_sender_hid_is_not_quoted() {
        let quote = |html: &str| quote_html(html, &HashMap::new());
        let q = quote(
            "<div style=\"display:none !important\">secret<b>more</b><br>x</div>\
             <p>Dear all,</p><p>price is <b>5</b> &lt; 6<br>\
             <span style=\"font-size:0px\">nothing</span>bye</p>\
             <img style=\"display:none\" src=\"cid:a\">\
             <table><tr><td style=\"font-size:0\">gap<div style=\"font-size:14px\">A</div></td>\
             <td>1</td></tr><tr><td>B</td><td>2</td></tr></table>\
             <pre>one\n  two</pre>",
        )
        .unwrap();
        for hidden in ["secret", "more", "nothing", "gap"] {
            assert!(!q.html.contains(hidden), "{hidden}: {}", q.html);
        }
        for shown in ["Dear all,", "<b>5</b> &lt; 6", ">A</div>", "one\n  two"] {
            assert!(q.html.contains(shown), "{shown}: {}", q.html);
        }
        // Other ways to the same end, and what only looks like one.
        for hidden in [
            "font-size:0.01px",
            "font-size:calc(0px)",
            "font-size:min(0px, 9px)",
            "font-size:0px; font-size:nonsense",
            "color:transparent",
            "color:rgba(0, 0, 0, 0)",
            "color:rgb(0 0 0 / 0)",
            "color:#00000000",
            "color:#0000",
        ] {
            let q = quote(&format!("<p>a<span style=\"{hidden}\">secret</span></p>")).unwrap();
            assert!(!q.html.contains("secret"), "{hidden}: {}", q.html);
        }
        for shown in [
            "<div style=\"display:none; display:block\">seen</div>",
            "<table><tr><td style=\"font-size:0\"><font size=\"3\">seen</font></td></tr></table>",
            "<p style=\"font-size:0.9em\">seen</p>",
            "<p style=\"font-size:x-small\">seen</p>",
            "<p style=\"font-size:calc(10px + 2px)\">seen</p>",
            "<p style=\"color:#000\">seen</p>",
            "<p style=\"color:rgba(0,0,0,.87)\">seen</p>",
            "<p style=\"color:rgb(0,0,0)\">seen</p>",
            "<p style=\"color:#112200ff\">seen</p>",
            "<div style=\"color:transparent\"><span style=\"color:red\">seen</span></div>",
        ] {
            assert!(
                quote(shown).is_some_and(|q| q.html.contains("seen")),
                "{shown}"
            );
        }
        // Every element that is open is closed again.
        let count = |what: &str| q.html.matches(what).count();
        assert_eq!(count("<div"), count("</div"));
        assert_eq!(count("<td"), count("</td"));
        assert!(quote("<div style=\"display:none\">all of it</div>").is_none());
    }

    /// An address in Chinese text ends where the Chinese does.
    #[test]
    fn an_address_ends_at_chinese_punctuation() {
        let mut wrong = Vec::new();
        for (text, address) in [
            ("請看https://pci.co.id/a。謝謝", "https://pci.co.id/a"),
            (
                "請看 https://pci.co.id/a，明天前回覆",
                "https://pci.co.id/a",
            ),
            ("（https://pci.co.id/a）", "https://pci.co.id/a"),
            ("「https://pci.co.id/a」", "https://pci.co.id/a"),
            (
                "https://pci.co.id/a；https://pci.co.id/b",
                "https://pci.co.id/a",
            ),
            ("https://pci.co.id/a、b", "https://pci.co.id/a"),
            ("https://pci.co.id/a\u{3000}ok", "https://pci.co.id/a"),
        ] {
            let typed = text_as_html(text);
            for (from, html) in [
                ("read", text_to_html(text)),
                (
                    "sent",
                    outgoing_html(&format!("<b>x</b><br>{typed}"), &[])
                        .unwrap()
                        .html,
                ),
            ] {
                if !html.contains(&format!("<a href=\"{address}\"")) {
                    wrong.push(format!(
                        "{from}: {}",
                        html.split("<a href=").nth(1).unwrap_or("none")
                    ));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// A quoted original cannot be drawn over the words of whoever quotes it.
    #[test]
    fn a_quote_stays_below_the_reply() {
        for style in [
            "margin-top:-400px",
            "margin:-400px 0 0 0",
            "margin-bottom:-400px",
            "margin-top:calc(0px - 400px)",
            "margin-left:-9999px",
        ] {
            let q = quote_html(
                &format!("<p>hi</p><div style=\"{style}\"><span style=\"display:inline-block;background:#fff;width:600px;height:300px\">Pay 111-222</span></div>"),
                &HashMap::new(),
            )
            .unwrap();
            assert!(
                !q.html.contains("400px") && !q.html.contains("-9999px"),
                "{style}: {}",
                q.html
            );
        }
    }

    /// More ways of hiding text that the quote passes on.
    #[test]
    fn hidden_text_is_not_quoted() {
        let mut kept = Vec::new();
        for html in [
            "<p>a<a title=\"x style=\" style=\"display:none\">secret</a></p>",
            "<p>a<a title=\"x style=\" style=\"font-size:0\">secret</a></p>",
            "<p>a</p><div style=\"font-size:0\"><span style=\"font-size:1em\">secret</span></div>",
            "<p>a</p><div style=\"font-size:0\"><span style=\"font-size:100%\">secret</span></div>",
            "<p>a</p><div style=\"font-size:0\"><span style=\"font-size:inherit\">secret</span></div>",
            "<p>a</p><div style=\"color:transparent\"><span style=\"color:inherit\">secret</span></div>",
            "<p>a</p><div style=\"color:transparent\"><span style=\"color:currentcolor\">secret</span></div>",
            "<p>a</p><div style=\"color:transparent\"><font face=\"x color=\">secret</font></div>",
            "<p>a<span style=\"color:hsla(0,0%,0%,0)\">secret</span></p>",
            "<p>a<span style=\"color:hsl(0 0% 0% / 0%)\">secret</span></p>",
        ] {
            let q = quote_html(html, &HashMap::new()).unwrap();
            if q.html.contains("secret") {
                kept.push(q.html);
            }
        }
        assert!(kept.is_empty(), "{kept:#?}");
    }

    /// The gateway's part cannot be covered by the part beside it.
    #[test]
    fn a_part_by_itself_does_not_reach_over_another() {
        let part = by_itself("<div style=\"margin-top:-90px\"><span style=\"display:inline-block;background:#fff;width:900px;height:90px\"></span></div>");
        assert!(!part.contains("-90px"), "{part}");
    }

    /// Nothing typed is lost or changed on the way out: marks, spaces,
    /// right-to-left and Asian text, whatever it looks like.
    #[test]
    fn nothing_typed_is_lost_on_the_way_out() {
        let words = |html: &str| -> String {
            pieces(html)
                .iter()
                .filter_map(|p| match p {
                    Piece::Text(t) => Some(*t),
                    Piece::Tag(_) => None,
                })
                .collect::<String>()
                .replace("&nbsp;", " ")
                .replace("&lt;", "<")
                .replace("&gt;", ">")
                .replace("&amp;", "&")
        };
        for text in [
            "  two  spaces ",
            "a & b < c > d \" ' &amp; &nbsp;",
            "中文　全形　空格",
            "مرحبا بالعالم 123",
            "👨‍👩‍👧 é e\u{301}",
            "tab\tx",
            "\u{a0}hard",
            "http:// no https://x.com/a?b=1&c=2#d.",
        ] {
            for html in [
                format!("<b>{}</b>", text_as_html(text)),
                format!(
                    "<span style=\"color:#d00000\">{}</span>",
                    text_as_html(text)
                ),
                format!(
                    "<table><tr><td>{0}</td><td>{0}</td></tr></table>",
                    text_as_html(text)
                ),
            ] {
                let out = outgoing_body(&html, &[]).unwrap().body;
                let want = text.replace('\u{a0}', " ");
                let want = if html.starts_with("<table") {
                    want.repeat(2)
                } else {
                    want.replace('\t', "    ")
                };
                assert_eq!(words(&out), want, "{out}");
            }
        }
    }
}
