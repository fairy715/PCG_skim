//! A cheap look at a mail's HTML before the real parser sees it (fork
//! addition).
//!
//! html5ever, which ammonia parses with, has shapes whose cost grows with the
//! square of their size: hundreds of distinct formatting elements left open
//! and rebuilt in front of every later block (27 KB of HTML took 213 MB),
//! thousands of elements nested inside each other, a tag with a hundred
//! thousand attributes. Opening such a mail must not hang or exhaust the app,
//! so it is shown as plain text instead. Real mail never comes close to the
//! limits below.
//!
//! The scan is one linear pass that tokenizes the way html5ever does where it
//! matters — comments, raw-text elements, quoted attribute values — so an end
//! tag hidden where the parser ignores it cannot talk the counts down. What
//! it cannot follow (CDATA, script escapes) it refuses.

/// Formatting elements (other than `a`, of which the parser keeps one) open
/// at once.
const MAX_OPEN_FORMATTING: usize = 100;
/// Elements nested inside each other.
const MAX_DEPTH: usize = 2000;
/// Attributes on one tag.
const MAX_ATTRIBUTES: usize = 1000;

/// The formatting elements html5ever re-opens after a block closes them.
const FORMATTING: &[&str] = &[
    "b", "big", "code", "em", "font", "i", "nobr", "s", "small", "strike", "strong", "tt", "u",
];
/// Elements that nest nothing, or that the next sibling closes, so they do
/// not deepen the tree.
const FLAT: &[&str] = &[
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source",
    "track", "wbr", "p", "li", "dd", "dt", "option", "optgroup", "tr", "td", "th", "tbody",
    "thead", "tfoot", "colgroup", "caption", "html", "head", "body", "rb", "rt", "rp", "rtc",
];
/// Elements whose content is text up to their own end tag.
const RAW_TEXT: &[&str] = &[
    "style", "script", "title", "textarea", "xmp", "iframe", "noembed", "noframes", "noscript",
];

pub fn too_costly(html: &str) -> bool {
    let b = html.as_bytes();
    let n = b.len();
    let mut i = 0;
    let mut depth = 0usize;
    let mut formatting = 0usize;
    let mut in_select = false;
    let starts = |at: usize, s: &[u8]| {
        b.len() >= at + s.len() && b[at..at + s.len()].eq_ignore_ascii_case(s)
    };
    let find = |from: usize, s: &[u8]| {
        b.get(from..)
            .and_then(|rest| rest.windows(s.len()).position(|w| w == s))
            .map(|p| from + p)
    };

    while let Some(lt) = b[i..].iter().position(|&c| c == b'<').map(|p| i + p) {
        i = lt + 1;
        if starts(i, b"!--") {
            // Comment: up to `-->` or `--!>`; `<!-->` and `<!--->` end at once.
            let body = i + 3;
            if starts(body, b">") || starts(body, b"->") {
                i = body + 1;
                continue;
            }
            let end = (body..n).find(|&j| starts(j, b"-->") || starts(j, b"--!>"));
            match end {
                Some(j) => i = j + 3,
                None => return false,
            }
            continue;
        }
        if starts(i, b"![cdata[") {
            return true;
        }
        let end_tag = b.get(i) == Some(&b'/');
        let name_start = if end_tag { i + 1 } else { i };
        if !b.get(name_start).is_some_and(u8::is_ascii_alphabetic) {
            // `<!…>`, `<?…>` and `</…` without a name are bogus comments up to
            // the next `>`; a lone `<` is text.
            if matches!(b.get(i), Some(b'!' | b'?')) || end_tag {
                match find(i, b">") {
                    Some(j) => i = j + 1,
                    None => return false,
                }
            }
            continue;
        }
        let mut j = name_start;
        while j < n && !matches!(b[j], b'\t' | b'\n' | b'\x0c' | b'\r' | b' ' | b'/' | b'>') {
            j += 1;
        }
        let name = html[name_start..j].to_ascii_lowercase();
        let (attributes, after) = scan_attributes(b, j);
        if attributes > MAX_ATTRIBUTES {
            return true;
        }
        i = after;
        let name = name.as_str();

        if end_tag {
            if in_select {
                // Inside a select the parser drops every other end tag.
                if name == "select" {
                    in_select = false;
                    depth = depth.saturating_sub(1);
                }
                continue;
            }
            if FORMATTING.contains(&name) {
                formatting = formatting.saturating_sub(1);
            } else if !FLAT.contains(&name) {
                depth = depth.saturating_sub(1);
            }
            continue;
        }

        if name == "plaintext" {
            return false; // everything after is text
        }
        if RAW_TEXT.contains(&name) {
            let close = format!("</{name}");
            let mut from = i;
            let end = loop {
                let Some(at) = (from..n).find(|&k| starts(k, close.as_bytes())) else {
                    break None;
                };
                if matches!(
                    b.get(at + close.len()),
                    None | Some(b'\t' | b'\n' | b'\x0c' | b'\r' | b' ' | b'/' | b'>')
                ) {
                    break Some(at);
                }
                from = at + 1;
            };
            let Some(end) = end else { return false };
            // Script text has escape states that can swallow `</script>`.
            if name == "script" && find(i, b"<!--").is_some_and(|c| c < end) {
                return true;
            }
            i = end;
            continue;
        }
        if name == "select" {
            in_select = true;
        }
        if FORMATTING.contains(&name) {
            formatting += 1;
            if formatting > MAX_OPEN_FORMATTING {
                return true;
            }
        } else if !FLAT.contains(&name) {
            depth += 1;
            if depth > MAX_DEPTH {
                return true;
            }
        }
    }
    false
}

/// Count a tag's attributes from just after its name; returns the count and
/// the position after the closing `>`.
fn scan_attributes(b: &[u8], mut i: usize) -> (usize, usize) {
    let space = |c: u8| matches!(c, b'\t' | b'\n' | b'\x0c' | b'\r' | b' ');
    let mut count = 0;
    let n = b.len();
    loop {
        while i < n && (space(b[i]) || b[i] == b'/') {
            i += 1;
        }
        if i >= n {
            return (count, n);
        }
        if b[i] == b'>' {
            return (count, i + 1);
        }
        // An attribute name runs to space, `/`, `>` or `=`; its first
        // character may be `=`.
        count += 1;
        i += 1;
        while i < n && !space(b[i]) && !matches!(b[i], b'/' | b'>' | b'=') {
            i += 1;
        }
        while i < n && space(b[i]) {
            i += 1;
        }
        if i < n && b[i] == b'=' {
            i += 1;
            while i < n && space(b[i]) {
                i += 1;
            }
            match b.get(i) {
                Some(&q @ (b'"' | b'\'')) => {
                    i = b[i + 1..]
                        .iter()
                        .position(|&c| c == q)
                        .map_or(n, |p| i + 1 + p + 1);
                }
                _ => {
                    while i < n && !space(b[i]) && b[i] != b'>' {
                        i += 1;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_mail_is_parsed() {
        let newsletter =
            "<table><tr><td><b>Hi</b> <font color=red>there</font></td></tr></table>".repeat(2000);
        assert!(!too_costly(&newsletter));
        assert!(!too_costly("<p>a < b and c > d</p><!-- <b><b><b> -->"));
        assert!(!too_costly(&"<p><b>sloppy".repeat(50)));
        assert!(!too_costly(&format!(
            "<img src=\"data:image/png;base64,{}\">",
            "A".repeat(100_000)
        )));
    }

    #[test]
    fn the_costly_shapes_are_refused() {
        let reopened: String = (0..500).map(|k| format!("<b a={k}>")).collect();
        assert!(too_costly(&format!(
            "<div>{reopened}</div>{}",
            "<div>x</div>".repeat(2000)
        )));
        assert!(too_costly(&"<div>".repeat(5000)));
        let attributes: String = (0..5000).map(|k| format!(" a{k}=1")).collect();
        assert!(too_costly(&format!("<div{attributes}>")));
    }

    #[test]
    fn end_tags_the_parser_ignores_do_not_count() {
        // Sixty open at a time stays under the limit only if the hidden end
        // tags were real; they are not, so ten rounds make six hundred.
        let round = |cover: &dyn Fn(&str) -> String| -> String {
            let open: String = (0..60).map(|k| format!("<b a={k}>")).collect();
            format!("{open}{}", cover(&"</b>".repeat(60)))
        };
        let covers: [&dyn Fn(&str) -> String; 4] = [
            &|h| format!("<!--{h}-->"),
            &|h| format!("<style>{h}</style>"),
            &|h| format!("<select>{h}</select>"),
            &|h| format!("<title>{h}</titlex></title>"),
        ];
        for cover in covers {
            let doc = round(cover).repeat(10);
            assert!(too_costly(&doc), "{doc:.80}");
        }
        // The same rounds with real end tags are fine.
        assert!(!too_costly(&round(&|h| h.to_string()).repeat(10)));
        // A quoted `>` or `<` stays inside its attribute.
        let quoted: String = (0..2000).map(|k| format!(" a{k}=\"<>\"")).collect();
        assert!(too_costly(&format!("<div{quoted}>")));
        assert!(too_costly("<svg><![CDATA[</b>]]></svg>"));
    }
}
