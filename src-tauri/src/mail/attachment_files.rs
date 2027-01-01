//! Attachment files on disk (fork addition): their names, the "downloaded
//! from the internet" mark, and which kinds are never opened directly.
//!
//! Every attachment comes from a stranger until proven otherwise. Windows
//! decides how careful to be with a file from its Mark of the Web: with it,
//! SmartScreen checks a program before it runs and Office opens documents in
//! Protected View with macros blocked. Browsers write that mark on every
//! download, so this does too, on every attachment file written for opening
//! or saved by the user.

use std::path::Path;

/// Longest attachment file name kept on disk, in UTF-16 units (what Windows
/// counts). Windows caps a whole path at 260 by default, and the cache
/// directory takes its share.
const MAX_FILE_NAME_UNITS: usize = 100;

/// A name safe to create inside the attachment cache: nothing a file system
/// reserves, no trailing dot or space (which Windows would silently drop,
/// leaving the stored path pointing at nothing), and short enough that a
/// sender's 300-character file name cannot make the write fail. The extension
/// survives the cut.
pub fn safe_file_name(name: &str) -> String {
    let mut clean: Vec<char> = name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || ".-_ ()".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    while matches!(clean.last(), Some('.' | ' ')) {
        clean.pop();
    }
    if clean.is_empty() {
        return "attachment".to_string();
    }
    let units = |chars: &[char]| chars.iter().map(|c| c.len_utf16()).sum::<usize>();
    if units(&clean) <= MAX_FILE_NAME_UNITS {
        return clean.into_iter().collect();
    }
    let ext_start = clean
        .iter()
        .rposition(|c| *c == '.')
        .filter(|dot| clean.len() - dot <= 12)
        .unwrap_or(clean.len());
    let (stem, ext) = clean.split_at(ext_start);
    let mut room = MAX_FILE_NAME_UNITS - units(ext);
    let mut kept = String::new();
    for c in stem {
        if c.len_utf16() > room {
            break;
        }
        room -= c.len_utf16();
        kept.push(*c);
    }
    kept.extend(ext);
    kept
}

/// Write an attachment's bytes and mark the file as downloaded from the
/// internet. All of it or nothing: half a file only takes up room.
pub fn write(path: &Path, data: &[u8]) -> std::io::Result<()> {
    if let Err(e) = std::fs::write(path, data) {
        let _ = std::fs::remove_file(path);
        return Err(e);
    }
    mark_from_internet(path);
    Ok(())
}

/// The name offered for saving a file: the sender's, without any folder or
/// server they put in front of it. Windows would go there — and sign in.
pub fn name_to_save(name: &str) -> String {
    let last = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let clean: String = crate::mail::parse::shown(last)
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let clean = clean.trim().trim_end_matches(['.', ' ']);
    if clean.is_empty() {
        return "attachment".into();
    }
    clean.to_string()
}

/// Give `path` the Mark of the Web (zone 3, Internet). Best effort: a drive
/// without alternate data streams (FAT32, exFAT, some network shares) cannot
/// hold it, and the file is still useful without it.
pub fn mark_from_internet(path: &Path) {
    #[cfg(windows)]
    {
        let mut stream = path.as_os_str().to_owned();
        stream.push(":Zone.Identifier");
        if let Err(e) = std::fs::write(&stream, b"[ZoneTransfer]\r\nZoneId=3\r\n") {
            tracing::debug!(error = %e, "cannot mark an attachment as downloaded");
        }
    }
    #[cfg(not(windows))]
    let _ = path;
}

/// File kinds that run code, or hand it to something that does, when opened:
/// programs, scripts, shortcuts, installers, disk images (which hide their
/// contents from the Mark of the Web), help files, and files that connect the
/// computer to a server of the sender's choosing (remote desktops, libraries,
/// themes). One click on such an
/// attachment would run whatever a sender chose, so it is never opened from
/// the mail; it can still be saved, marked, and opened deliberately.
const RUNS_CODE: &[&str] = &[
    "ade",
    "adp",
    "app",
    "appinstaller",
    "application",
    "appref-ms",
    "appx",
    "appxbundle",
    "bas",
    "bat",
    "cer",
    "chm",
    "cmd",
    "com",
    "cpl",
    "crt",
    "deskthemepack",
    "diagcab",
    "dll",
    "exe",
    "gadget",
    "hlp",
    "hta",
    "img",
    "inf",
    "ins",
    "iqy",
    "iso",
    "isp",
    "jar",
    "jnlp",
    "js",
    "jse",
    "lib",
    "library-ms",
    "lnk",
    "mde",
    "accde",
    "odc",
    "oqy",
    "dqy",
    "rqy",
    "msc",
    "msh",
    "msh1",
    "msh2",
    "msi",
    "msix",
    "msixbundle",
    "msp",
    "mst",
    "msu",
    "ocx",
    "pif",
    "ps1",
    "ps1xml",
    "ps2",
    "ps2xml",
    "psc1",
    "psc2",
    "psd1",
    "psm1",
    "py",
    "pyc",
    "pyw",
    "pyz",
    "pyzw",
    "rdp",
    "reg",
    "scf",
    "scr",
    "sct",
    "search-ms",
    "searchconnector-ms",
    "settingcontent-ms",
    "shb",
    "shs",
    "sys",
    "theme",
    "themepack",
    "url",
    "vb",
    "vbe",
    "vbs",
    "vhd",
    "vhdx",
    "vsix",
    "vxd",
    "website",
    "ws",
    "wsb",
    "wsc",
    "wsf",
    "wsh",
    "xbap",
    "xll",
];

/// Whether opening a file of this name would run code. Windows ignores
/// trailing dots and spaces, so `invoice.exe. ` counts as `.exe`.
pub fn runs_code(name: &str) -> bool {
    let name = name.trim_end_matches(['.', ' ']);
    let Some((_, ext)) = name.rsplit_once('.') else {
        return false;
    };
    let ext = ext.to_ascii_lowercase();
    RUNS_CODE.contains(&ext.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_to_save_says_nothing_about_where() {
        for (name, offered) in [
            ("\\\\evil.example\\s\\invoice.pdf", "invoice.pdf"),
            ("..\\..\\Startup\\a.pdf", "a.pdf"),
            ("C:\\x/報價單、第二版.xlsx", "報價單、第二版.xlsx"),
            ("C:a.pdf", "C_a.pdf"),
            ("what?.txt. ", "what_.txt"),
            ("dir/", "attachment"),
        ] {
            assert_eq!(name_to_save(name), offered);
        }
    }

    #[test]
    fn names_stay_inside_the_cache_and_keep_their_extension() {
        assert_eq!(safe_file_name("報告 (final).xlsx"), "報告 (final).xlsx");
        assert_eq!(safe_file_name("a/b\\c:d*.txt"), "a_b_c_d_.txt");
        assert_eq!(safe_file_name("..\\..\\x"), ".._.._x");
        let units = |s: &str| s.encode_utf16().count();
        let long = format!("{}.pdf", "x".repeat(300));
        let safe = safe_file_name(&long);
        assert_eq!(units(&safe), MAX_FILE_NAME_UNITS);
        assert!(safe.ends_with(".pdf"));
        assert_eq!(
            units(&safe_file_name(&"y".repeat(400))),
            MAX_FILE_NAME_UNITS
        );
        // Outside the basic plane a character is two units to Windows.
        let wide = safe_file_name(&format!("{}.doc", "𠀀".repeat(101)));
        assert!(units(&wide) <= MAX_FILE_NAME_UNITS && wide.ends_with(".doc"));
        // Windows drops a trailing dot or space; the name must match the file.
        assert_eq!(safe_file_name("a. "), "a");
        assert_eq!(safe_file_name(".."), "attachment");
        assert_eq!(safe_file_name(""), "attachment");
    }

    #[test]
    fn files_that_connect_to_a_senders_server_are_not_opened_either() {
        for name in [
            "Server.rdp",
            "Docs.library-ms",
            "x.theme",
            "setup.appinstaller",
            "a.pyw",
        ] {
            assert!(runs_code(name), "{name}");
        }
        for name in [
            "plan.one",
            "report.html",
            "drawing.svg",
            "stock.mdb",
            "python",
        ] {
            assert!(!runs_code(name), "{name}");
        }
    }

    #[test]
    fn programs_scripts_and_shortcuts_run_code() {
        for name in [
            "setup.exe",
            "INVOICE.PDF.EXE",
            "invoice.exe.",
            "invoice.exe . ",
            "run.lnk",
            "x.hta",
            "a.js",
            "b.vbs",
            "c.ps1",
            "d.bat",
            "e.cmd",
            "f.scr",
            "g.msi",
            "disk.iso",
            "help.chm",
            "0_invoice.exe",
        ] {
            assert!(runs_code(name), "{name}");
        }
    }

    #[test]
    fn documents_and_pictures_do_not() {
        for name in [
            "report.pdf",
            "sheet.xlsx",
            "macro.docm",
            "photo.jpg",
            "archive.zip",
            "notes.txt",
            "exe",
            "",
            "readme",
            "file.exe.pdf",
        ] {
            assert!(!runs_code(name), "{name}");
        }
    }
}
