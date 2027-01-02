//! Where the backups are: a folder, or a folder of a NAS reached over WebDAV.
//!
//! Most of the company's NAS cannot be had as a network drive, and not every
//! computer is to have a program for it. WebDAV is what the makers of both
//! kinds in use offer over HTTPS. Windows can show such a place as a drive,
//! but breaks off at large files; here the app speaks it by itself.
//!
//! Names are relative to the place, with `/`. What goes wrong is an
//! [`std::io::Error`] in both cases, so that the rest need not know which.

use super::patiently;
use reqwest::header::{CONTENT_LENGTH, RANGE};
use reqwest::{Method, StatusCode, Url};
use std::collections::HashSet;
use std::io::{Cursor, Error, ErrorKind, Read, Result, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Where backups are, or one of the folders in it.
#[derive(Debug, Clone)]
pub enum Place {
    Folder(PathBuf),
    Dav(Dav),
}

/// One thing in a folder.
pub struct Item {
    pub name: String,
    pub dir: bool,
    /// `None` when the server does not say, which is not the same as nothing.
    pub size: Option<u64>,
}

/// What is to be written.
pub enum Source<'a> {
    Bytes(&'a [u8]),
    File(&'a mut std::fs::File),
}

impl From<&Path> for Place {
    fn from(path: &Path) -> Self {
        Self::Folder(path.to_path_buf())
    }
}

/// Whether a saved place is on a NAS, and not a folder.
pub fn is_dav(place: &str) -> bool {
    place.starts_with("https://")
}

/// A path in a folder, for a name with `/`.
fn under(dir: &Path, name: &str) -> PathBuf {
    let mut path = dir.to_path_buf();
    path.extend(name.split('/').filter(|part| !part.is_empty()));
    path
}

impl Place {
    /// As it is shown, and kept in the settings. Never with a password.
    pub fn shown(&self) -> String {
        match self {
            Self::Folder(path) => path.to_string_lossy().into_owned(),
            Self::Dav(dav) => dav.url.as_str().trim_end_matches('/').to_string(),
        }
    }

    pub fn below(&self, name: &str) -> Self {
        match self {
            Self::Folder(path) => Self::Folder(under(path, name)),
            Self::Dav(dav) => Self::Dav(Dav {
                url: dav.at(name, true),
                ..dav.clone()
            }),
        }
    }

    pub fn parent(&self) -> Option<Self> {
        match self {
            Self::Folder(path) => path.parent().map(Self::from),
            Self::Dav(dav) => Some(Self::Dav(Dav {
                url: dav.url.join("..").ok().filter(|up| *up != dav.url)?,
                ..dav.clone()
            })),
        }
    }

    pub fn name(&self) -> Option<String> {
        match self {
            Self::Folder(path) => Some(path.file_name()?.to_string_lossy().into_owned()),
            Self::Dav(dav) => segments(&dav.url).pop(),
        }
    }

    /// That it is there, and a folder.
    pub fn reach(&self) -> Result<()> {
        match self {
            Self::Folder(path) => std::fs::read_dir(path).map(|_| ()),
            Self::Dav(dav) => dav.reach(),
        }
    }

    /// Who signs in there, if anyone.
    pub fn user(&self) -> Option<&str> {
        match self {
            Self::Folder(_) => None,
            Self::Dav(dav) => Some(&dav.user),
        }
    }

    pub fn password(&self) -> Option<&str> {
        match self {
            Self::Folder(_) => None,
            Self::Dav(dav) => Some(&dav.password),
        }
    }

    /// What is in a folder.
    pub fn list(&self, name: &str) -> Result<Vec<Item>> {
        match self {
            Self::Folder(path) => std::fs::read_dir(under(path, name))?
                .map(|entry| {
                    let entry = entry?;
                    let dir = entry.file_type()?.is_dir();
                    Ok(Item {
                        name: entry.file_name().to_string_lossy().into_owned(),
                        dir,
                        // On Windows the listing says it: nothing is asked
                        // again.
                        size: if dir {
                            None
                        } else {
                            Some(entry.metadata()?.len())
                        },
                    })
                })
                .collect(),
            Self::Dav(dav) => dav.list(name),
        }
    }

    pub fn open(&self, name: &str) -> Result<Box<dyn Read>> {
        Ok(match self {
            Self::Folder(path) => {
                let path = under(path, name);
                Box::new(patiently(10, || std::fs::File::open(&path))?)
            }
            Self::Dav(dav) => Box::new(Download::start(dav, dav.at(name, false))?),
        })
    }

    /// That there is a file or folder of this name; `""` for the place itself.
    pub fn has(&self, name: &str) -> Result<()> {
        match self {
            Self::Folder(path) => std::fs::metadata(under(path, name)).map(|_| ()),
            Self::Dav(dav) => dav.about(dav.at(name, name.is_empty()), "0").map(|_| ()),
        }
    }

    pub fn remove(&self, name: &str) -> Result<()> {
        match self {
            Self::Folder(path) => std::fs::remove_file(under(path, name)),
            Self::Dav(dav) => dav
                .ask(|_| Ok(dav.request(Method::DELETE, dav.at(name, false))))
                .map(|_| ()),
        }
    }

    /// Make a folder, unless it is there, and those it is in.
    pub fn make_dir(&self, name: &str) -> Result<()> {
        match self {
            Self::Folder(path) => std::fs::create_dir_all(under(path, name)),
            Self::Dav(dav) => dav.make_dir(name),
        }
    }

    /// Write a file: as `part` first, which `check` reads back, and only then
    /// under its own name. What has the right name is whole.
    pub fn put(
        &self,
        name: &str,
        part: &str,
        mut from: Source,
        check: impl FnOnce(Box<dyn Read>) -> Result<bool>,
    ) -> Result<()> {
        let written = (|| {
            match self {
                Self::Folder(path) => {
                    let mut file = std::fs::File::create(under(path, part))?;
                    match &mut from {
                        Source::Bytes(bytes) => file.write_all(bytes)?,
                        Source::File(from) => {
                            std::io::copy(from, &mut file)?;
                        }
                    }
                    file.sync_all()?;
                }
                Self::Dav(dav) => dav.send(part, &mut from)?,
            }
            if !check(self.open(part)?)? {
                return Err(Error::other("what was written reads back wrong"));
            }
            self.rename(part, name)
        })();
        if written.is_err() {
            let _ = self.remove(part);
        }
        written
    }

    fn rename(&self, from: &str, to: &str) -> Result<()> {
        let once = || match self {
            Self::Folder(path) => {
                patiently(10, || std::fs::rename(under(path, from), under(path, to)))
            }
            Self::Dav(dav) => dav.rename(from, to),
        };
        // The folders are made once each, when one turns out missing.
        match (once(), to.rsplit_once('/')) {
            (Err(e), Some((dir, _))) if e.kind() == ErrorKind::NotFound => {
                self.make_dir(dir)?;
                once()
            }
            (done, _) => done,
        }
    }

    /// How many bytes can still be written, if that can be told.
    pub fn room(&self) -> Option<u64> {
        match self {
            Self::Folder(path) => crate::db::maintenance::disk_free(path),
            Self::Dav(dav) => dav.room(),
        }
    }
}

/// A folder on a server that speaks WebDAV.
#[derive(Clone)]
pub struct Dav {
    /// Ends in `/`.
    url: Url,
    user: String,
    password: String,
    client: reqwest::Client,
    /// Folders that are known to be there.
    known: Arc<Mutex<HashSet<Url>>>,
    /// The server says how much room there is, as far as is known.
    tells_room: Arc<AtomicBool>,
    /// Whether the user wants no more of it.
    stop: fn() -> bool,
    /// Everything here is called from threads that may wait.
    runtime: tokio::runtime::Handle,
}

impl std::fmt::Debug for Dav {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Without the password.
        f.write_str(self.url.as_str())
    }
}

/// What a server answered, as the code the screen has words for.
#[derive(Debug)]
pub struct Refusal {
    pub code: &'static str,
    /// Only this one file was not wanted.
    pub one: bool,
    what: String,
}
impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.what)
    }
}
impl std::error::Error for Refusal {}

pub fn refusal(e: &Error) -> Option<&Refusal> {
    e.get_ref()?.downcast_ref()
}

fn refused(kind: ErrorKind, code: &'static str, what: impl std::fmt::Display) -> Error {
    Error::new(
        kind,
        Refusal {
            code,
            one: false,
            what: what.to_string(),
        },
    )
}

/// What an answer other than yes means.
fn verdict(method: &Method, status: StatusCode) -> Error {
    let what = format!("{method}: the server answered {status}");
    let (kind, code) = match status.as_u16() {
        401 => (ErrorKind::PermissionDenied, "backup_login"),
        403 => (ErrorKind::PermissionDenied, "backup_denied"),
        // 409: the folder it would be in is not there.
        404 | 409 | 410 => (ErrorKind::NotFound, "backup_gone"),
        300..=399 | 400 | 405 | 501 => (ErrorKind::Unsupported, "backup_address"),
        // Something between here and there takes the place of the server, and
        // the server does not know itself by the name it has outside.
        502 if method.as_str() == "MOVE" => (ErrorKind::Unsupported, "backup_address"),
        502..=504 => (ErrorKind::NotConnected, "backup_gone"),
        507 => (ErrorKind::StorageFull, "backup_full"),
        _ => (ErrorKind::Other, "backup_io"),
    };
    Error::new(
        kind,
        Refusal {
            code,
            one: matches!(status.as_u16(), 403 | 413 | 415 | 422),
            what,
        },
    )
}

/// What is wrong with the encryption, if that is what an error is about. It
/// lies in others, which do not all own up to it as their source.
fn tls_trouble<'a>(e: &'a (dyn std::error::Error + 'static)) -> Option<&'a rustls::Error> {
    if let Some(tls) = e.downcast_ref() {
        return Some(tls);
    }
    let within = e.downcast_ref::<Error>().and_then(Error::get_ref);
    within
        .and_then(|inner| tls_trouble(inner))
        .or_else(|| tls_trouble(e.source()?))
}

/// What kept a request from being answered. The address is left out: nothing
/// is to be read from a log that was not meant for it.
fn unanswered(e: reqwest::Error) -> Error {
    let e = e.without_url();
    match tls_trouble(&e) {
        Some(tls @ rustls::Error::InvalidCertificate(_)) => {
            return refused(ErrorKind::ConnectionRefused, "backup_certificate", tls);
        }
        // It speaks, but not this: the port of something else.
        Some(tls @ rustls::Error::InvalidMessage(_)) => {
            return refused(ErrorKind::Unsupported, "backup_address", tls);
        }
        _ => {}
    }
    let mut what = e.to_string();
    let mut cause = std::error::Error::source(&e);
    while let Some(c) = cause {
        what = format!("{what}: {c}");
        cause = c.source();
    }
    refused(ErrorKind::NotConnected, "backup_gone", what)
}

/// The address as it is used, from the way people write and copy it.
pub fn address(typed: &str) -> Option<Url> {
    let typed = typed.trim().replace('\\', "/");
    let typed = typed.trim_start_matches('/');
    let full = match typed.split_once("://") {
        Some(_) => typed.to_string(),
        None => format!("https://{typed}"),
    };
    let mut url = Url::parse(&full).ok()?;
    // The password goes along with every request.
    let safe = url.scheme() == "https" || (cfg!(test) && url.host_str() == Some("127.0.0.1"));
    if !safe || url.host_str().is_none_or(str::is_empty) {
        return None;
    }
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    url.set_query(None);
    url.set_fragment(None);
    url.path_segments_mut().ok()?.pop_if_empty().push("");
    Some(url)
}

/// The parts of an address's path, as they were before they were packed for
/// it.
fn segments(url: &Url) -> Vec<String> {
    url.path()
        .split('/')
        .filter(|part| !part.is_empty())
        .map(|part| {
            percent_encoding::percent_decode_str(part)
                .decode_utf8_lossy()
                .into_owned()
        })
        .collect()
}

/// The user stopped it. Not `Interrupted`: whoever reads a file to its end
/// takes that for "again".
const STOPPED: ErrorKind = ErrorKind::ConnectionAborted;

/// How often a request is made before its failure counts. A NAS wakes its
/// disks, a wireless network has a gap.
const TRIES: u32 = 3;
/// How long nothing may move, of what is sent or what is answered.
const PATIENCE: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 60 });
/// The longest list of files that is read.
const MAX_LIST: usize = 64 * 1024 * 1024;

impl Dav {
    /// `runtime` runs the requests, which are made from other threads. They are
    /// broken off once `stop` says so.
    pub fn new(
        url: Url,
        user: &str,
        password: &str,
        runtime: tokio::runtime::Handle,
        stop: fn() -> bool,
    ) -> crate::error::Result<Self> {
        let client = crate::net::http_builder()
            // Another place would be given the password.
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(15))
            .build()
            .map_err(|e| crate::error::SkimError::other("backup_io", e.to_string()))?;
        Ok(Self {
            url,
            user: user.to_string(),
            password: password.to_string(),
            client,
            known: Arc::default(),
            tells_room: Arc::new(AtomicBool::new(true)),
            stop,
            runtime,
        })
    }

    fn at(&self, name: &str, dir: bool) -> Url {
        let mut url = self.url.clone();
        if let Ok(mut path) = url.path_segments_mut() {
            path.pop_if_empty();
            path.extend(name.split('/').filter(|part| !part.is_empty()));
            if dir {
                path.push("");
            }
        }
        url
    }

    fn request(&self, method: Method, url: Url) -> reqwest::RequestBuilder {
        self.client
            .request(method, url)
            .basic_auth(&self.user, Some(&self.password))
    }

    /// Wait for `what`, for as long as something moves and the user does not
    /// want it stopped.
    fn wait<T>(
        &self,
        moved: &Moved,
        what: impl std::future::Future<Output = reqwest::Result<T>>,
    ) -> Result<T> {
        let given_up = async {
            loop {
                tokio::time::sleep(Duration::from_millis(200)).await;
                if (self.stop)() {
                    return refused(STOPPED, "backup_stopped", "stopped");
                }
                if moved.ago() > PATIENCE {
                    return refused(ErrorKind::TimedOut, "backup_gone", "no answer in time");
                }
            }
        };
        self.runtime.block_on(async {
            tokio::select! {
                done = what => done.map_err(unanswered),
                e = given_up => Err(e),
            }
        })
    }

    /// Make a request, and again if the server or the line to it has a bad
    /// moment.
    fn ask(
        &self,
        mut make: impl FnMut(&Moved) -> Result<reqwest::RequestBuilder>,
    ) -> Result<reqwest::Response> {
        let mut tried = 1;
        loop {
            let moved = Moved::default();
            let (client, request) = make(&moved)?.build_split();
            let request = request.map_err(unanswered)?;
            let method = request.method().clone();
            let error = match self.wait(&moved, client.execute(request)) {
                // Where several things are asked about in one, 207 is the yes.
                // To anything else it is a no, for a part of it.
                Ok(answer)
                    if answer.status().is_success()
                        && (answer.status() == StatusCode::MULTI_STATUS)
                            == (method.as_str() == "PROPFIND") =>
                {
                    return Ok(answer);
                }
                Ok(answer) if answer.status().is_success() && method.as_str() == "PROPFIND" => {
                    return Err(refused(
                        ErrorKind::Unsupported,
                        "backup_address",
                        "this does not speak WebDAV",
                    ));
                }
                Ok(answer) => {
                    let status = answer.status();
                    let passing = matches!(status.as_u16(), 207 | 408 | 423 | 429 | 500..=504)
                        && status != StatusCode::NOT_IMPLEMENTED;
                    let error = verdict(&method, status);
                    if !passing {
                        return Err(error);
                    }
                    error
                }
                Err(e) if matches!(e.kind(), ErrorKind::NotConnected | ErrorKind::TimedOut) => e,
                Err(e) => return Err(e),
            };
            if tried == TRIES {
                return Err(error);
            }
            self.pause(tried)?;
            tried += 1;
        }
    }

    fn pause(&self, tried: u32) -> Result<()> {
        let long = if cfg!(test) {
            Duration::from_millis(10)
        } else {
            Duration::from_secs(u64::from(tried * tried) * 2)
        };
        let begun = Instant::now();
        while begun.elapsed() < long {
            if (self.stop)() {
                return Err(refused(STOPPED, "backup_stopped", "stopped"));
            }
            std::thread::sleep(long.min(Duration::from_millis(200)));
        }
        Ok(())
    }

    /// What the server says of a file or folder, and of what is in it with a
    /// depth of 1. The thing itself comes first.
    fn about(&self, url: Url, depth: &str) -> Result<Vec<Entry>> {
        self.ask_about(url, depth, "<D:resourcetype/><D:getcontentlength/>")
    }

    fn ask_about(&self, url: Url, depth: &str, wanted: &str) -> Result<Vec<Entry>> {
        let wanted = format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
             <D:propfind xmlns:D=\"DAV:\"><D:prop>{wanted}</D:prop></D:propfind>"
        );
        let method = Method::from_bytes(b"PROPFIND").expect("a word");
        let mut answer = self.ask(|_| {
            Ok(self
                .request(method.clone(), url.clone())
                .header("Depth", depth)
                .header("Content-Type", "application/xml; charset=utf-8")
                .body(wanted.clone()))
        })?;
        let mut text = Vec::new();
        while let Some(chunk) = self.next(&mut answer)? {
            text.extend_from_slice(chunk.as_ref());
            if text.len() > MAX_LIST {
                return Err(Error::other("the list of files has no end"));
            }
        }
        let entries = in_order(entries(&text, &url)?, &segments(&url))?;
        match entries[0].status {
            Some(status) if !(200..300).contains(&status) => {
                let status = StatusCode::from_u16(status).unwrap_or(StatusCode::NOT_FOUND);
                Err(verdict(&method, status))
            }
            _ => Ok(entries),
        }
    }

    fn next(&self, answer: &mut reqwest::Response) -> Result<Option<impl AsRef<[u8]>>> {
        self.wait(&Moved::default(), answer.chunk())
    }

    fn list(&self, name: &str) -> Result<Vec<Item>> {
        let items: Vec<Item> = self
            .about(self.at(name, true), "1")?
            .into_iter()
            // The folder itself.
            .skip(1)
            .filter_map(|mut entry| {
                Some(Item {
                    name: entry.path.pop()?,
                    dir: entry.dir,
                    size: entry.size,
                })
            })
            .collect();
        let mut known = self.known.lock().unwrap_or_else(|e| e.into_inner());
        let dirs = items.iter().filter(|item| item.dir);
        known.extend(dirs.map(|dir| self.at(&format!("{name}/{}", dir.name), true)));
        drop(known);
        Ok(items)
    }

    /// How much may still be written, from a server that says. Most do not.
    fn room(&self) -> Option<u64> {
        if !self.tells_room.load(Ordering::Relaxed) {
            return None;
        }
        let room = self
            .ask_about(self.url.clone(), "0", "<D:quota-available-bytes/>")
            .ok()
            .and_then(|entries| entries.first()?.room);
        self.tells_room.store(room.is_some(), Ordering::Relaxed);
        room
    }

    /// That this is a folder on a server that speaks WebDAV, and lets us in.
    pub fn reach(&self) -> Result<()> {
        let wrong = |what| refused(ErrorKind::Unsupported, "backup_address", what);
        match self.about(self.url.clone(), "0") {
            Ok(entries) if entries.first().is_some_and(|e| e.dir) => Ok(()),
            Ok(_) => Err(wrong("this is no folder".to_string())),
            // Something is there, and answers.
            Err(e) if e.kind() == ErrorKind::NotFound => Err(wrong(e.to_string())),
            Err(e) => Err(e),
        }
    }

    fn make_dir(&self, name: &str) -> Result<()> {
        let method = Method::from_bytes(b"MKCOL").expect("a word");
        let make = || {
            self.ask(|_| Ok(self.request(method.clone(), self.at(name, true))))
                .map(|_| ())
        };
        // That of `""` is not ours to make.
        let up = name.rsplit_once('/').map(|(up, _)| up);
        let up = up.or((!name.is_empty()).then_some(""));
        match (make(), up) {
            (Ok(()), _) => Ok(()),
            (Err(e), Some(up)) if e.kind() == ErrorKind::NotFound => {
                self.make_dir(up)?;
                make()
            }
            // Most say 405 to one that is there, but not all.
            (Err(e), _) => match self.about(self.at(name, true), "0") {
                Ok(_) => Ok(()),
                Err(why) if e.kind() == ErrorKind::Unsupported => Err(why),
                Err(_) => Err(e),
            },
        }
    }

    fn send(&self, name: &str, from: &mut Source) -> Result<()> {
        let size = match from {
            Source::Bytes(bytes) => bytes.len() as u64,
            Source::File(file) => file.seek(SeekFrom::End(0))?,
        };
        self.ask(|moved| {
            let body = match from {
                Source::Bytes(bytes) => stream(Cursor::new(bytes.to_vec()), moved.clone()),
                Source::File(file) => {
                    file.seek(SeekFrom::Start(0))?;
                    // No more than was promised, should it still be growing.
                    stream(file.try_clone()?.take(size), moved.clone())
                }
            };
            Ok(self
                .request(Method::PUT, self.at(name, false))
                // Said beforehand: there are servers that make an empty file
                // of one that comes in pieces.
                .header(CONTENT_LENGTH, size)
                .header("Content-Type", "application/octet-stream")
                .body(body))
        })
        .map(|_| ())
    }

    /// The folder is there, or is made.
    fn ensure(&self, name: &str) -> Result<()> {
        let url = self.at(name, true);
        let known = || self.known.lock().unwrap_or_else(|e| e.into_inner());
        if known().contains(&url) {
            return Ok(());
        }
        self.make_dir(name)?;
        known().insert(url);
        Ok(())
    }

    fn rename(&self, from: &str, to: &str) -> Result<()> {
        // Not when it turns out missing: one server says 409 then, as it
        // should, and the next that something went wrong.
        if let Some((dir, _)) = to.rsplit_once('/') {
            self.ensure(dir)?;
        }
        let method = Method::from_bytes(b"MOVE").expect("a word");
        self.ask(|_| {
            Ok(self
                .request(method.clone(), self.at(from, false))
                .header("Destination", self.at(to, false).as_str())
                .header("Overwrite", "T"))
        })
        .map(|_| ())
        .or_else(|e| match e.kind() {
            // It was there a moment ago. The answer to the first time was
            // lost, and not what it did.
            ErrorKind::NotFound => self.about(self.at(to, false), "0").map(|_| ()),
            _ => Err(e),
        })
    }
}

/// When something last moved.
#[derive(Clone)]
struct Moved(Arc<Mutex<Instant>>);
impl Default for Moved {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(Instant::now())))
    }
}
impl Moved {
    fn now(&self) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
    }
    fn ago(&self) -> Duration {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).elapsed()
    }
}

/// A file as the body of a request, read as it is sent.
fn stream(from: impl Read + Send + 'static, moved: Moved) -> reqwest::Body {
    reqwest::Body::wrap_stream(futures::stream::unfold(Some(from), move |from| {
        moved.now();
        next_of(from)
    }))
}

async fn next_of<R: Read>(from: Option<R>) -> Option<(Result<Vec<u8>>, Option<R>)> {
    let mut from = from?;
    let mut buf = vec![0u8; 128 * 1024];
    match from.read(&mut buf) {
        Ok(0) => None,
        Ok(n) => {
            buf.truncate(n);
            Some((Ok(buf), Some(from)))
        }
        Err(e) => Some((Err(e), None)),
    }
}

/// A file being read from a server. A line that breaks is taken up again
/// where it was: a mailbox takes long enough for that to happen.
struct Download {
    dav: Dav,
    url: Url,
    answer: reqwest::Response,
    chunk: Vec<u8>,
    /// How much of `chunk` has been handed out.
    used: usize,
    /// How much of the file has arrived.
    at: u64,
    broken: u32,
}

impl Download {
    fn start(dav: &Dav, url: Url) -> Result<Self> {
        Ok(Self {
            answer: dav.ask(|_| Ok(dav.request(Method::GET, url.clone())))?,
            dav: dav.clone(),
            url,
            chunk: Vec::new(),
            used: 0,
            at: 0,
            broken: 0,
        })
    }

    /// Go on from where it broke off.
    fn resume(&mut self) -> Result<()> {
        let (dav, url, at) = (&self.dav, &self.url, self.at);
        let mut answer = dav.ask(|_| {
            Ok(dav
                .request(Method::GET, url.clone())
                .header(RANGE, format!("bytes={at}-")))
        })?;
        // One that does not do that begins again.
        let mut skip = if answer.status() == StatusCode::PARTIAL_CONTENT {
            0
        } else {
            at
        };
        while skip > 0 {
            let Some(chunk) = dav.next(&mut answer)? else {
                return Err(refused(
                    ErrorKind::NotConnected,
                    "backup_gone",
                    "the file is shorter than it was",
                ));
            };
            let chunk = chunk.as_ref();
            let n = (chunk.len() as u64).min(skip);
            skip -= n;
            if skip == 0 {
                self.chunk = chunk[n as usize..].to_vec();
                self.used = 0;
                self.at += self.chunk.len() as u64;
            }
        }
        self.answer = answer;
        Ok(())
    }
}

impl Read for Download {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        while self.used == self.chunk.len() {
            match self.dav.next(&mut self.answer) {
                Ok(None) => return Ok(0),
                Ok(Some(chunk)) => {
                    self.chunk = chunk.as_ref().to_vec();
                    self.used = 0;
                    self.at += self.chunk.len() as u64;
                }
                Err(e) if self.broken == TRIES || e.kind() == STOPPED => {
                    return Err(e);
                }
                Err(_) => {
                    self.broken += 1;
                    self.dav.pause(self.broken)?;
                    self.resume()?;
                }
            }
        }
        let n = (self.chunk.len() - self.used).min(buf.len());
        buf[..n].copy_from_slice(&self.chunk[self.used..self.used + n]);
        self.used += n;
        Ok(n)
    }
}

/// A server's list of what is in a folder, for a test to look at.
#[cfg(test)]
pub fn read_list(text: &[u8], base: &Url) -> Result<Vec<(String, bool, Option<u64>)>> {
    let all = in_order(entries(text, base)?, &segments(base))?;
    let items = all.into_iter().skip(1);
    Ok(items
        .map(|mut e| (e.path.pop().unwrap_or_default(), e.dir, e.size))
        .collect())
}

/// One file or folder in a server's answer.
#[derive(Debug, Default, PartialEq)]
struct Entry {
    path: Vec<String>,
    dir: bool,
    size: Option<u64>,
    /// How much may be written there.
    room: Option<u64>,
    /// What became of the question about this one, if that was said.
    status: Option<u16>,
}

/// What was asked about first, and then what is in it. An error if it is not
/// among them: then they are not what they are taken for. (A server may know
/// itself by another path than the one it is reached by.)
fn in_order(mut all: Vec<Entry>, asked: &[String]) -> Result<Vec<Entry>> {
    all.sort_by_key(|entry| entry.path.len());
    let first = all.first().map(|entry| entry.path.clone());
    if let Some(itself) = first {
        let same = |a: Option<&String>, b: Option<&String>| {
            a.map(|a| a.to_lowercase()) == b.map(|b| b.to_lowercase())
        };
        let alone = all.len() == 1;
        let inside =
            |entry: &Entry| entry.path.len() == itself.len() + 1 && entry.path.starts_with(&itself);
        if all[1..].iter().all(inside) && (!alone || same(itself.last(), asked.last())) {
            return Ok(all);
        }
    }
    Err(refused(
        ErrorKind::Unsupported,
        "backup_address",
        "the list is of something else",
    ))
}

/// Read what a server answered to a question about a folder.
fn entries(text: &[u8], base: &Url) -> Result<Vec<Entry>> {
    use quick_xml::events::Event;
    let wrong = |e: &dyn std::fmt::Display| {
        refused(
            ErrorKind::Unsupported,
            "backup_address",
            format!("the list cannot be read: {e}"),
        )
    };
    let mut reader = quick_xml::Reader::from_reader(text);
    let (mut all, mut buf) = (Vec::new(), Vec::new());
    let mut now: Option<Entry> = None;
    // What is said in one `propstat`, which holds only if its status does.
    let mut part: Option<Entry> = None;
    let mut whole = false;
    let mut said = String::new();
    loop {
        // Whatever prefix a server gives its names.
        match reader.read_event_into(&mut buf).map_err(|e| wrong(&e))? {
            Event::Eof if whole => return Ok(all),
            Event::Eof => return Err(wrong(&"it breaks off")),
            Event::Start(tag) | Event::Empty(tag) => {
                match tag.local_name().as_ref() {
                    b"response" => now = Some(Entry::default()),
                    b"propstat" => part = Some(Entry::default()),
                    b"collection" => {
                        if let Some(part) = &mut part {
                            part.dir = true;
                        }
                    }
                    _ => {}
                }
                said.clear();
            }
            Event::Text(text) => said.push_str(&text.decode().map_err(|e| wrong(&e))?),
            Event::CData(text) => said.push_str(&text.decode().map_err(|e| wrong(&e))?),
            Event::GeneralRef(of) => {
                match of.resolve_char_ref() {
                    Ok(Some(c)) => said.push(c),
                    _ => said.push_str(match &*of {
                        b"amp" => "&",
                        b"apos" => "'",
                        b"quot" => "\"",
                        b"lt" => "<",
                        _ => ">",
                    }),
                };
            }
            Event::End(tag) => {
                let text = said.trim();
                let status = || text.split(' ').nth(1)?.parse::<u16>().ok();
                match (tag.local_name().as_ref(), &mut now, &mut part) {
                    (b"multistatus", ..) => whole = true,
                    (b"getcontentlength", _, Some(part)) => part.size = text.parse().ok(),
                    (b"quota-available-bytes", _, Some(part)) => part.room = text.parse().ok(),
                    (b"status", _, Some(part)) => part.status = status(),
                    (b"status", Some(entry), None) => entry.status = status(),
                    (b"href", Some(entry), None) if entry.path.is_empty() => {
                        if let Ok(url) = base.join(text) {
                            entry.path = segments(&url);
                        }
                    }
                    (b"propstat", Some(entry), Some(said)) => {
                        if said.status.is_none_or(|s| (200..300).contains(&s)) {
                            entry.dir |= said.dir;
                            entry.size = entry.size.or(said.size);
                            entry.room = entry.room.or(said.room);
                        }
                        part = None;
                    }
                    (b"response", ..) => all.extend(now.take()),
                    _ => {}
                }
                said.clear();
            }
            _ => {}
        }
        buf.clear();
    }
}
