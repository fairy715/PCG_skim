//! The text of a message whose body exists only as rich text (fork addition).
//!
//! Outlook keeps the body of a message written in its Rich Text format as
//! compressed RTF, in a `winmail.dat` and in an Outlook data file alike. Most
//! such messages carry a plain-text version too; for those that do not, this
//! brings out the words. The formatting is left behind.
//!
//! The input is the sender's: every read is checked, the size of what comes
//! out is bounded, and nothing nests on the stack.

use crate::mail::tnef;

/// What the window holds before the first byte is read ([MS-OXRTFCP] 2.1.3.1).
const PRIMED: &[u8] = b"{\\rtf1\\ansi\\mac\\deff0\\deftab720{\\fonttbl;}\
{\\f0\\fnil \\froman \\fswiss \\fmodern \\fscript \\fdecor MS Sans SerifSymbolArial\
Times New RomanCourier{\\colortbl\\red0\\green0\\blue0\r\n\\par \
\\pard\\plain\\f0\\fs20\\b\\i\\u\\tab\\tx";
const WINDOW: usize = 4096;
/// More rich text than this is not a letter.
const MAX_RTF: usize = 32 * 1024 * 1024;
/// Word goes a few dozen groups deep. Each one is remembered until it ends,
/// and a document of nothing but `{` would take a gigabyte.
const MAX_GROUPS: usize = 1_000;
/// Nor is this much text: a novel has less.
const MAX_TEXT: usize = 2 * 1024 * 1024;

/// What a rich-text body says.
#[derive(Debug, PartialEq)]
pub struct Words {
    pub text: String,
    /// There was more than words in it: a picture, a link, an HTML original.
    pub lossy: bool,
}

/// The words of a compressed rich-text body, or `None` when there are none or
/// it is not one.
pub fn text_of_compressed(data: &[u8]) -> Option<Words> {
    let rtf = decompress(data)?;
    let text = to_text(&rtf);
    let text = text.trim().to_string();
    let more = ["\\pict", "\\object", "\\fldinst", "\\fromhtml"];
    let lossy = || {
        more.iter()
            .any(|word| rtf.windows(word.len()).any(|w| w == word.as_bytes()))
    };
    (!text.is_empty()).then(|| Words {
        lossy: lossy(),
        text,
    })
}

fn decompress(data: &[u8]) -> Option<Vec<u8>> {
    let word = |at: usize| -> Option<u32> {
        Some(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?))
    };
    let size = (word(4)? as usize).min(MAX_RTF);
    let body = data.get(16..)?;
    match data.get(8..12)? {
        b"MELA" => return Some(body[..size.min(body.len())].to_vec()),
        b"LZFu" => {}
        _ => return None,
    }
    let mut window = [b' '; WINDOW];
    window[..PRIMED.len()].copy_from_slice(PRIMED);
    let mut at = PRIMED.len();
    let mut out = Vec::with_capacity(size.min(body.len().saturating_mul(9)));
    let mut input = body.iter().copied();
    // A body that is cut short gives what it still has.
    'all: while let Some(control) = input.next() {
        for bit in 0..8 {
            if out.len() >= size {
                break 'all;
            }
            let Some(first) = input.next() else {
                break 'all;
            };
            if control >> bit & 1 == 0 {
                out.push(first);
                window[at] = first;
                at = (at + 1) % WINDOW;
                continue;
            }
            let Some(second) = input.next() else {
                break 'all;
            };
            let token = usize::from(u16::from_be_bytes([first, second]));
            let (from, len) = (token >> 4, (token & 0xF) + 2);
            if from == at {
                break 'all; // the end marker
            }
            for i in 0..len {
                let byte = window[(from + i) % WINDOW];
                out.push(byte);
                window[at] = byte;
                at = (at + 1) % WINDOW;
            }
        }
    }
    Some(out)
}

/// What a `{ … }` group passes on to the ones inside it.
#[derive(Clone, Copy)]
struct Group {
    /// Nothing in it is text (a font table, a picture).
    silent: bool,
    fonts: bool,
    /// Text marked as hidden (`\v`).
    hidden: bool,
    /// How many characters stand after a `\u` for readers without Unicode.
    fallback: usize,
    font: i32,
}

/// The text of an RTF document.
fn to_text(rtf: &[u8]) -> String {
    let mut out = Text::default();
    let mut groups: Vec<Group> = Vec::new();
    let mut here = Group {
        silent: false,
        fonts: false,
        hidden: false,
        fallback: 1,
        font: 0,
    };
    let mut ansi = 1252u32;
    let mut default_font = 0;
    let mut pages: std::collections::HashMap<i32, u32> = Default::default();
    let mut skip = 0usize;
    let mut i = 0;
    while i < rtf.len() && out.len() < MAX_TEXT {
        let byte = rtf[i];
        i += 1;
        let page = |group: &Group, pages: &std::collections::HashMap<i32, u32>, ansi: u32| {
            pages.get(&group.font).copied().unwrap_or(ansi)
        };
        match byte {
            b'{' => {
                if groups.len() >= MAX_GROUPS {
                    break;
                }
                groups.push(here);
                skip = 0;
            }
            b'}' => {
                if let Some(outer) = groups.pop() {
                    here = outer;
                }
                skip = 0;
            }
            // Outlook ends the document with a zero byte.
            b'\r' | b'\n' | 0 => {}
            b'\\' => {
                let Some(&next) = rtf.get(i) else { break };
                if !next.is_ascii_alphabetic() {
                    i += 1;
                    if next == b'\'' {
                        let hex = rtf.get(i..i + 2).and_then(|h| std::str::from_utf8(h).ok());
                        let Some(byte) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) else {
                            continue;
                        };
                        i += 2;
                        if skip > 0 {
                            skip -= 1;
                        } else if !here.silent && !here.hidden {
                            out.byte(byte, page(&here, &pages, ansi));
                        }
                        continue;
                    }
                    let said = match next {
                        b'*' => {
                            here.silent = true;
                            continue;
                        }
                        b'\\' | b'{' | b'}' => next as char,
                        b'~' => ' ',
                        b'_' => '-',
                        b'\r' | b'\n' => '\n',
                        _ => continue,
                    };
                    if skip > 0 {
                        skip -= 1;
                    } else if !here.silent && !here.hidden {
                        out.char(said);
                    }
                    continue;
                }
                let name_at = i;
                while rtf.get(i).is_some_and(u8::is_ascii_alphabetic) {
                    i += 1;
                }
                let name = &rtf[name_at..i];
                let number_at = i;
                if rtf.get(i) == Some(&b'-') {
                    i += 1;
                }
                while rtf.get(i).is_some_and(u8::is_ascii_digit) {
                    i += 1;
                }
                let number: Option<i32> = std::str::from_utf8(&rtf[number_at..i])
                    .ok()
                    .and_then(|n| n.parse().ok());
                if rtf.get(i) == Some(&b' ') {
                    i += 1;
                }
                let n = number.unwrap_or(0);
                match name {
                    b"bin" => {
                        i = i.saturating_add(usize::try_from(n).unwrap_or(0));
                        continue;
                    }
                    b"fonttbl" => (here.silent, here.fonts) = (true, true),
                    b"colortbl" | b"stylesheet" | b"info" | b"pict" | b"object" | b"header"
                    | b"headerl" | b"headerr" | b"headerf" | b"footer" | b"footerl"
                    | b"footerr" | b"footerf" | b"themedata" | b"fldinst" | b"revtbl"
                    | b"filetbl" | b"xe" | b"tc" => here.silent = true,
                    b"deff" => (default_font, here.font) = (n, n),
                    b"plain" => (here.font, here.hidden) = (default_font, false),
                    b"v" => here.hidden = number != Some(0),
                    b"ansicpg" => ansi = u32::try_from(n).unwrap_or(1252),
                    b"f" => here.font = n,
                    b"fcharset" if here.fonts => {
                        if let Some(page) = page_of_charset(n) {
                            pages.insert(here.font, page);
                        }
                    }
                    b"uc" => here.fallback = usize::try_from(n).unwrap_or(1).min(16),
                    _ => {}
                }
                if here.silent || here.hidden {
                    // What stands in for a hidden character is hidden too.
                    if name == b"u" {
                        skip = here.fallback;
                    }
                    continue;
                }
                match name {
                    b"u" => {
                        out.unit(n as u16);
                        skip = here.fallback;
                        continue;
                    }
                    b"par" | b"line" | b"sect" | b"page" | b"row" => out.char('\n'),
                    b"tab" | b"cell" => out.char('\t'),
                    b"emdash" => out.char('—'),
                    b"endash" => out.char('–'),
                    b"bullet" => out.char('•'),
                    b"lquote" => out.char('‘'),
                    b"rquote" => out.char('’'),
                    b"ldblquote" => out.char('“'),
                    b"rdblquote" => out.char('”'),
                    _ => {}
                }
            }
            _ if skip > 0 => skip -= 1,
            _ if here.silent || here.hidden => {}
            // Not escaped as it should be, or the letters of the document.
            _ => out.byte(byte, page(&here, &pages, ansi)),
        }
    }
    out.finish()
}

/// Text put together from single bytes in some code page, UTF-16 units and
/// whole characters. Bytes and units are held back until something else
/// follows: a Chinese character is two of the one, an emoji two of the other.
#[derive(Default)]
struct Text {
    done: String,
    bytes: Vec<u8>,
    page: u32,
    units: Vec<u16>,
}

impl Text {
    /// How long it can be by now: a byte or a unit takes up to three.
    fn len(&self) -> usize {
        self.done.len() + 3 * (self.bytes.len() + self.units.len())
    }
    fn byte(&mut self, byte: u8, page: u32) {
        if !self.units.is_empty() || page != self.page {
            self.settle();
        }
        self.page = page;
        self.bytes.push(byte);
    }
    fn unit(&mut self, unit: u16) {
        if !self.bytes.is_empty() {
            self.settle();
        }
        self.units.push(unit);
    }
    fn char(&mut self, c: char) {
        self.settle();
        self.done.push(c);
    }
    fn settle(&mut self) {
        if !self.bytes.is_empty() {
            let bytes = std::mem::take(&mut self.bytes);
            self.done.push_str(&tnef::decode_page(&bytes, self.page));
        }
        if !self.units.is_empty() {
            let units = std::mem::take(&mut self.units);
            self.done.push_str(&String::from_utf16_lossy(&units));
        }
    }
    fn finish(mut self) -> String {
        self.settle();
        self.done
    }
}

/// The code page a font's character set stands for.
fn page_of_charset(charset: i32) -> Option<u32> {
    Some(match charset {
        128 => 932,
        129 => 949,
        134 => 936,
        136 => 950,
        161 => 1253,
        162 => 1254,
        163 => 1258,
        177 => 1255,
        178 => 1256,
        186 => 1257,
        204 => 1251,
        222 => 874,
        238 => 1250,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The example of [MS-OXRTFCP] 3.1.
    const HELLO: &[u8] = &[
        0x2d, 0x00, 0x00, 0x00, 0x2b, 0x00, 0x00, 0x00, 0x4c, 0x5a, 0x46, 0x75, 0xf1, 0xc5, 0xc7,
        0xa7, 0x03, 0x00, 0x0a, 0x00, 0x72, 0x63, 0x70, 0x67, 0x31, 0x32, 0x35, 0x42, 0x32, 0x0a,
        0xf3, 0x20, 0x68, 0x65, 0x6c, 0x09, 0x00, 0x20, 0x62, 0x77, 0x05, 0xb0, 0x6c, 0x64, 0x7d,
        0x0a, 0x80, 0x0f, 0xa0,
    ];

    #[test]
    fn a_compressed_body_is_read() {
        assert_eq!(PRIMED.len(), 207);
        assert_eq!(
            decompress(HELLO).unwrap(),
            b"{\\rtf1\\ansi\\ansicpg1252\\pard hello world}\r\n"
        );
        let hello = text_of_compressed(HELLO).unwrap();
        assert_eq!((hello.text.as_str(), hello.lossy), ("hello world", false));
        let body = br#"{\rtf1{\field{\*\fldinst HYPERLINK "http://x"}{\fldrslt here}}}"#;
        let size = (body.len() as u32).to_le_bytes();
        let linked = [&[0; 4][..], &size, b"MELA", &[0; 4], body].concat();
        let linked = text_of_compressed(&linked).unwrap();
        assert_eq!((linked.text.as_str(), linked.lossy), ("here", true));
        let plain = [&[0; 4][..], &[7, 0, 0, 0], b"MELA", &[0; 4], b"{\\rtf1 a}"].concat();
        assert_eq!(text_of_compressed(&plain), None, "cut to its size");
        assert_eq!(text_of_compressed(b"LZFu"), None);
    }

    #[test]
    fn the_words_come_out_in_their_own_script() {
        for (rtf, text) in [
            (
                r"{\rtf1\ansi{\fonttbl{\f0 Arial;}}Dear \b Ann\b0 ,\par x\{y\}}",
                "Dear Ann,\nx{y}",
            ),
            ("{\\rtf1 end}\r\n\0", "end"),
            // 您好 in Big5, by the character set of its font.
            (
                r"{\rtf1\ansi\ansicpg1252{\fonttbl{\f1\fcharset136 PMingLiU;}}\f1 \'b1\'7a\'a6\'6e\f0  ok}",
                "您好 ok",
            ),
            // The same by the default font alone; and hidden words.
            (
                r"{\rtf1\ansi\deff1{\fonttbl{\f0 Arial;}{\f1\fcharset136 PMingLiU;}}\pard\plain \'b1\'7a{\v no\u22577?}\v x\v0  ok{\revtbl{Ann;}}}",
                "您 ok",
            ),
            // By the document's code page: 报价.
            (r"{\rtf1\ansi\ansicpg936 \'b1\'a8\'bc\'db}", "报价"),
            // In Unicode, with what stands in for it left out; and an emoji.
            (
                r"{\rtf1\uc1 a\u22577?b\uc2\u22909\'a6\'6ec \u-10179??\u-8704??}",
                "a報b好c 😀",
            ),
            // Links, tables, and what is no text at all.
            (
                r#"{\rtf1{\field{\*\fldinst HYPERLINK "http://x"}{\fldrslt here}}\par A\cell B\cell\row{\pict\bin4 }}}}}{\*\generator W;}z}"#,
                "here\nA\tB\t\nz",
            ),
            // HTML in RTF clothes, as Outlook wraps it.
            (
                r"{\rtf1\fromhtml1{\*\htmltag64 <p>}Hi\htmlrtf\par\htmlrtf0{\*\htmltag72 </p>}there}",
                "Hi\nthere",
            ),
        ] {
            assert_eq!(to_text(rtf.as_bytes()), text, "{rtf}");
        }
    }

    #[test]
    fn damaged_rich_text_does_no_harm() {
        for cut in 0..HELLO.len() {
            let _ = text_of_compressed(&HELLO[..cut]);
        }
        let mut seed = 1u32;
        for _ in 0..20_000 {
            let mut data = HELLO.to_vec();
            for _ in 0..4 {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let at = seed as usize >> 8;
                data[at % HELLO.len()] = seed as u8;
            }
            data[8..12].copy_from_slice(b"LZFu");
            let _ = text_of_compressed(&data);
        }
        let long = format!("{{\\rtf1 {}", "x".repeat(MAX_TEXT + 9));
        assert!(to_text(long.as_bytes()).len() <= MAX_TEXT);
        let deep = "{".repeat(200_000) + r"\bin999999999 \u99999999 \uc-5 \f-1 \'zz \";
        let _ = to_text(deep.as_bytes());
    }
}
