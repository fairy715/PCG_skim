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

/// Longest attachment file name kept on disk. Windows caps a whole path at
/// 260 characters by default, and the cache directory takes its share.
const MAX_FILE_NAME_CHARS: usize = 100;

/// A name safe to create inside the attachment cache: nothing a file system
/// reserves, and short enough that a sender's 300-character file name cannot
/// make the write fail. The extension survives the cut.
pub fn safe_file_name(name: &str) -> String {
    let clean: Vec<char> = name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || ".-_ ()".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    if clean.len() <= MAX_FILE_NAME_CHARS {
        return clean.into_iter().collect();
    }
    let ext_start = clean
        .iter()
        .rposition(|c| *c == '.')
        .filter(|dot| clean.len() - dot <= 12)
        .unwrap_or(clean.len());
    let ext = &clean[ext_start..];
    let keep = MAX_FILE_NAME_CHARS - ext.len();
    clean[..keep].iter().chain(ext).collect()
}

/// Write an attachment's bytes and mark the file as downloaded from the
/// internet.
pub fn write(path: &Path, data: &[u8]) -> std::io::Result<()> {
    std::fs::write(path, data)?;
    mark_from_internet(path);
    Ok(())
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
/// contents from the Mark of the Web) and help files. One click on such an
/// attachment would run whatever a sender chose, so it is never opened from
/// the mail; it can still be saved, marked, and opened deliberately.
const RUNS_CODE: &[&str] = &[
    "ade",
    "adp",
    "app",
    "appref-ms",
    "application",
    "bat",
    "cer",
    "chm",
    "cmd",
    "com",
    "cpl",
    "crt",
    "dll",
    "exe",
    "gadget",
    "hlp",
    "hta",
    "img",
    "inf",
    "ins",
    "iso",
    "isp",
    "jar",
    "js",
    "jse",
    "lib",
    "lnk",
    "mde",
    "msc",
    "msh",
    "msi",
    "msix",
    "msixbundle",
    "msp",
    "mst",
    "ocx",
    "pif",
    "ps1",
    "ps1xml",
    "ps2",
    "psc1",
    "psd1",
    "psm1",
    "reg",
    "scf",
    "scr",
    "sct",
    "search-ms",
    "settingcontent-ms",
    "shb",
    "shs",
    "sys",
    "url",
    "vb",
    "vbe",
    "vbs",
    "vhd",
    "vhdx",
    "vxd",
    "website",
    "ws",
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
    fn names_stay_inside_the_cache_and_keep_their_extension() {
        assert_eq!(safe_file_name("報告 (final).xlsx"), "報告 (final).xlsx");
        assert_eq!(safe_file_name("a/b\\c:d*.txt"), "a_b_c_d_.txt");
        assert_eq!(safe_file_name("..\\..\\x"), ".._.._x");
        let long = format!("{}.pdf", "x".repeat(300));
        let safe = safe_file_name(&long);
        assert_eq!(safe.chars().count(), MAX_FILE_NAME_CHARS);
        assert!(safe.ends_with(".pdf"));
        assert_eq!(
            safe_file_name(&"y".repeat(400)).chars().count(),
            MAX_FILE_NAME_CHARS
        );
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
