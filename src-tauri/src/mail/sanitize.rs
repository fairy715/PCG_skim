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
];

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

    let tags: HashSet<&str> = [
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
                    return Some(Cow::Borrowed(value));
                }
                return None;
            }
            if element == "img" && attribute == "src" {
                let lower = value.trim().to_lowercase();
                if let Some(cid) = lower.strip_prefix("cid:") {
                    return Some(Cow::Owned(cid_url(message_id, cid.trim())));
                }
                if lower.starts_with("data:image/") {
                    return Some(Cow::Owned(value.to_string()));
                }
                if lower.starts_with("http://") || lower.starts_with("https://") {
                    if allow_remote_images {
                        return Some(Cow::Owned(value.to_string()));
                    }
                    blocked_in_filter.fetch_add(1, Ordering::Relaxed);
                    return Some(Cow::Borrowed(""));
                }
                return None;
            }
            Some(Cow::Borrowed(value))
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
/// writes: text, line breaks, plain blocks, images, and pasted tables.
///
/// * Scripts, styles, event handlers, frames, forms and every attribute not
///   named below are dropped.
/// * An `<img>` survives only when it points at `cid:` + one of `own_images`
///   (the content ids of the images staged on this very draft). Anything else
///   — a remote address (pasted web content is full of tracking pixels),
///   `data:`, a content id from somewhere else — is removed with its tag.
/// * A table keeps its rows, cells and columns, `colspan`/`rowspan`, and on
///   cells and columns a `style` cut down by [`table_style`]. Inside a table
///   — and nowhere else — bold, italic, underline, strike, coloured text and
///   links to `http`, `https` and `mailto` addresses are kept as well.
///
/// `None` when nothing is left to send as HTML, or when the markup has a
/// shape that would cost the parser minutes (see `html_budget`): the message
/// then goes out as the plain text it always carries.
pub fn outgoing_html(html: &str, own_images: &[&str]) -> Option<OutgoingHtml> {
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
    for piece in pieces(&clean) {
        match piece {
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
                    // Formatting belongs to a pasted table. Typed text has
                    // none, so none is let through around it.
                    "b" | "i" | "u" | "s" | "span" if tables == 0 => continue,
                    "a" if closing => {
                        if !links.pop().unwrap_or(false) {
                            continue;
                        }
                    }
                    "a" => {
                        // One that lost its address is not a link.
                        let keep = tables > 0 && tag.contains(" href=\"");
                        links.push(keep);
                        if !keep {
                            continue;
                        }
                    }
                    _ => {}
                }
                body.push_str(tag);
                line_start = true;
            }
            Piece::Text(text) => {
                let linked = links.iter().any(|kept| *kept);
                if tables > 0 {
                    // A table's text is laid out by its cells: spaces are
                    // left to HTML (a hard space between rows would be
                    // thrown out of the table by whatever reads it), and
                    // what is a link already is not made one twice.
                    if linked {
                        body.push_str(text);
                    } else {
                        body.push_str(&linkify(text));
                    }
                } else {
                    body.push_str(&linkify(&keep_spaces(text, line_start)));
                }
                line_start = false;
                anything |= !text.trim().is_empty();
            }
        }
    }
    if !anything {
        return None;
    }
    // Said once more for the cells themselves, for the mail programs that
    // take a table's font from neither the block around it nor the table.
    let head_style = if any_table {
        format!("<style>table,td,th{{{OUTGOING_FONT}}}</style>")
    } else {
        String::new()
    };
    // A plain default look, on a block of its own: mail programs that ignore
    // a style on <body> still honour it here.
    let html = format!(
        "<!DOCTYPE html>\r\n<html><head><meta http-equiv=\"Content-Type\" \
         content=\"text/html; charset=utf-8\">{head_style}</head>\r\n<body><div \
         style=\"{OUTGOING_FONT}\">{body}</div></body></html>\r\n"
    );
    Some(OutgoingHtml { html, images })
}

/// Render a plain-text body as safe HTML: escape, linkify, preserve wrapping.
pub fn text_to_html(text: &str) -> String {
    let escaped = text
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    let linkified = linkify(&escaped);
    format!("<pre class=\"skim-plain\">{linkified}</pre>")
}

fn linkify(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find("http") {
        let (before, tail) = rest.split_at(pos);
        out.push_str(before);
        if tail.starts_with("http://") || tail.starts_with("https://") {
            let end = tail
                .find(|c: char| c.is_whitespace() || c == '"' || c == '\'' || c == '<')
                .unwrap_or(tail.len());
            // The text is already escaped, so the `>` that closes
            // `<https://example.com>` reads `&gt;` here — and a hard space
            // after an address reads `&nbsp;`. Neither is part of the address.
            let end = ["&gt;", "&lt;", "&nbsp;"]
                .iter()
                .filter_map(|stop| tail[..end].find(stop))
                .min()
                .unwrap_or(end);
            let (url, after) = tail.split_at(end);
            let trimmed = url.trim_end_matches(['.', ',', ')', ']', ';']);
            let extra = &url[trimmed.len()..];
            out.push_str(&format!(
                "<a href=\"{trimmed}\" rel=\"noopener noreferrer\">{trimmed}</a>{extra}"
            ));
            rest = after;
        } else {
            out.push_str("http");
            rest = &tail[4..];
        }
    }
    out.push_str(rest);
    out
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
            "<a ",
            "class=",
            "id=",
            "<b>",
            "<i>",
            "<u>",
            "<s>",
            "<span",
            "<table",
            "<td",
        ] {
            assert!(!html.contains(gone), "{gone} survived in {html}");
        }
        // The words stay, and so does the one image that is this draft's own.
        for kept in [
            "before",
            "click",
            "link",
            "<p>styled</p>",
            "bold it un st redafter",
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
    fn outgoing_html_formats_only_inside_a_table() {
        let out = sent(
            "<b>out</b> <a href=\"https://ok.example/out\">link out</a> \
             <span style=\"color:red\">red out</span>\
             <b><table><tr><td><b>in</b> <a href=\"https://ok.example/in\">link in</a></td>\
             <td><table><tr><td><i>deep</i></td></tr></table></td></tr></table></b> <i>after</i>",
        );
        let html = &out.html;
        assert_eq!(html.matches("<b>").count(), 1, "{html}");
        assert_eq!(html.matches("</b>").count(), 1, "{html}");
        assert!(html.contains("<td><b>in</b> "), "{html}");
        assert!(html.contains("<i>deep</i>"), "{html}");
        assert!(!html.contains("<i>after"), "{html}");
        assert!(!html.contains("<span"), "{html}");
        // The address typed outside is text; the one in the cell is a link.
        assert!(html.contains("out link out red out"), "{html}");
        assert_eq!(html.matches("<a ").count(), 1, "{html}");
        assert!(
            html.contains(
                "<a href=\"https://ok.example/in\" rel=\"noopener noreferrer\">link in</a>"
            ),
            "{html}"
        );
        assert_eq!(html.matches("<table").count(), 2, "{html}");
        assert_eq!(html.matches("</table>").count(), 2, "{html}");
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
}
