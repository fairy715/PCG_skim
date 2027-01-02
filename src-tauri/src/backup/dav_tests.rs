//! The same backups, on a server. The one here keeps its files in a folder,
//! speaks as much WebDAV as is needed, and can have its bad moments.

use super::place::{address, refusal, Dav, Place, Source};
use super::*;
use std::io::{BufRead, BufReader};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

fn runtime() -> tokio::runtime::Handle {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME
        .get_or_init(|| tokio::runtime::Runtime::new().unwrap())
        .handle()
        .clone()
}

/// Method, path, status and text of an answer.
type Twist = Box<dyn Fn(&str, &str, &mut u16, &mut Vec<u8>) + Send>;

#[derive(Default)]
struct Moods {
    /// Requests until every answer is this status; 0 for never.
    status: Mutex<Option<(i64, u16, &'static str)>>,
    seen: AtomicI64,
    /// How many downloads are cut off halfway.
    cut: AtomicI64,
    /// It answers ranges with the whole file.
    whole: std::sync::atomic::AtomicBool,
    /// What becomes of an answer on its way.
    twist: Mutex<Option<Twist>>,
    /// What was asked, as `METHOD path`.
    asked: Mutex<Vec<String>>,
}

struct Server {
    port: u16,
    dir: PathBuf,
    moods: Arc<Moods>,
}

impl Server {
    fn start() -> Self {
        let dir = std::env::temp_dir().join(format!("skim-dav-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("home")).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let moods = Arc::new(Moods::default());
        let (root, mood) = (dir.clone(), moods.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (root, mood) = (root.clone(), mood.clone());
                std::thread::spawn(move || {
                    let mut from = BufReader::new(stream.try_clone().unwrap());
                    while answer(&mut from, &stream, &root, &mood).is_some() {}
                });
            }
        });
        Self { port, dir, moods }
    }

    fn place(&self, path: &str, password: &str) -> Place {
        let url = address(&format!("http://127.0.0.1:{}/{path}", self.port)).unwrap();
        Place::Dav(Dav::new(url, "ann", password, runtime(), || false).unwrap())
    }

    fn home(&self) -> Place {
        self.place("home", "secret")
    }

    /// Every request after this many that is of this method gets this answer.
    fn refuse(&self, after: i64, status: u16, method: &'static str) {
        self.moods.seen.store(0, Ordering::SeqCst);
        *self.moods.status.lock().unwrap() = Some((after, status, method));
    }
    fn be_good(&self) {
        *self.moods.status.lock().unwrap() = None;
    }
    fn twist(&self, twist: impl Fn(&str, &str, &mut u16, &mut Vec<u8>) + Send + 'static) {
        *self.moods.twist.lock().unwrap() = Some(Box::new(twist));
    }
    fn straight(&self) {
        *self.moods.twist.lock().unwrap() = None;
    }
    fn asked(&self, method: &str) -> usize {
        let all = self.moods.asked.lock().unwrap();
        all.iter().filter(|a| a.starts_with(method)).count()
    }
    fn forget(&self) {
        self.moods.asked.lock().unwrap().clear();
    }
    /// What is on its disk, as the folder of this computer.
    fn own(&self) -> PathBuf {
        self.dir.join("home").join(folder_name())
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn answer(
    from: &mut BufReader<TcpStream>,
    mut to: &TcpStream,
    root: &Path,
    moods: &Moods,
) -> Option<()> {
    let mut line = String::new();
    if from.read_line(&mut line).ok()? == 0 {
        return None;
    }
    let mut words = line.split_whitespace();
    let (method, target) = (words.next()?.to_string(), words.next()?.to_string());
    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        from.read_line(&mut line).ok()?;
        let Some((key, value)) = line.trim_end().split_once(": ") else {
            break;
        };
        headers.insert(key.to_ascii_lowercase(), value.to_string());
    }
    let length = headers
        .get("content-length")
        .and_then(|l| l.parse::<usize>().ok());
    let mut body = vec![0; length.unwrap_or(0)];
    from.read_exact(&mut body).ok()?;
    let path_of = |target: &str| {
        let decoded = percent_encoding::percent_decode_str(target)
            .decode_utf8()
            .unwrap()
            .into_owned();
        let mut path = root.to_path_buf();
        path.extend(decoded.split('/').filter(|p| !p.is_empty()));
        path
    };
    let path = path_of(&target);
    moods
        .asked
        .lock()
        .unwrap()
        .push(format!("{method} {target}"));
    let mut say = |mut status: u16, head: &str, body: &[u8], mut length: usize| {
        let mut body = body.to_vec();
        if let Some(twist) = &*moods.twist.lock().unwrap() {
            let before = body.len();
            twist(&method, &target, &mut status, &mut body);
            length = length + body.len() - before;
        }
        let text = format!("HTTP/1.1 {status} X\r\nContent-Length: {length}\r\n{head}\r\n");
        to.write_all(text.as_bytes()).ok()?;
        to.write_all(&body).ok()?;
        to.flush().ok()
    };

    // "ann:secret"
    if headers.get("authorization").map(String::as_str) != Some("Basic YW5uOnNlY3JldA==") {
        return say(401, "WWW-Authenticate: Basic\r\n", b"", 0);
    }
    let mood = *moods.status.lock().unwrap();
    if let Some((after, status, which)) = mood {
        if (which.is_empty() || which == method)
            && moods.seen.fetch_add(1, Ordering::SeqCst) >= after
        {
            return say(status, "Location: https://elsewhere.example/\r\n", b"", 0);
        }
    }
    let status = match method.as_str() {
        "MKCOL" if path.exists() => 405,
        "MKCOL" => match std::fs::create_dir(&path) {
            Ok(()) => 201,
            Err(_) => 409,
        },
        // As those that do not know of bodies in pieces.
        "PUT" if length.is_none() => 411,
        "PUT" => match std::fs::write(&path, &body) {
            Ok(()) => 201,
            Err(_) => 409,
        },
        "DELETE" => match std::fs::remove_file(&path) {
            Ok(()) => 204,
            Err(_) => 404,
        },
        "MOVE" => {
            let url = reqwest::Url::parse(&headers["destination"]).unwrap();
            match std::fs::rename(&path, path_of(url.path())) {
                Ok(()) => 201,
                // As Apache has it.
                Err(_) if path.exists() => 500,
                Err(_) => 404,
            }
        }
        "GET" => {
            let Ok(all) = std::fs::read(&path) else {
                return say(404, "", b"", 0);
            };
            let range = headers
                .get("range")
                .and_then(|r| r.strip_prefix("bytes=")?.strip_suffix('-')?.parse().ok())
                .filter(|_| !moods.whole.load(Ordering::SeqCst));
            let (status, rest) = match range {
                Some(at) => (206, &all[at..]),
                None => (200, &all[..]),
            };
            if rest.len() > 1 && moods.cut.fetch_sub(1, Ordering::SeqCst) > 0 {
                say(status, "", &rest[..rest.len() / 2], rest.len());
                let _ = to.shutdown(std::net::Shutdown::Both);
                return None;
            }
            return say(status, "", rest, rest.len());
        }
        "PROPFIND" => {
            let Ok(meta) = std::fs::metadata(&path) else {
                return say(404, "", b"", 0);
            };
            let entry = |href: &str, dir: bool, size: u64| {
                let kind = if dir { "<d:collection/>" } else { "" };
                let href = href.replace('&', "&amp;");
                format!(
                    "<d:response><d:href>{href}</d:href><d:propstat><d:prop>\
                     <d:resourcetype>{kind}</d:resourcetype>\
                     <d:getcontentlength>{size}</d:getcontentlength></d:prop>\
                     <d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>"
                )
            };
            let mut text = String::from(
                "<?xml version=\"1.0\"?>\n<d:multistatus xmlns:d=\"DAV:\">\
                 <!-- nothing -->",
            );
            text += &entry(&target, meta.is_dir(), meta.len());
            if headers.get("depth").is_some_and(|d| d == "1") && meta.is_dir() {
                for file in std::fs::read_dir(&path).unwrap() {
                    let file = file.unwrap();
                    let meta = file.metadata().unwrap();
                    let name = file.file_name().to_string_lossy().into_owned();
                    let name = percent_encoding::utf8_percent_encode(
                        &name,
                        percent_encoding::NON_ALPHANUMERIC,
                    );
                    let slash = if meta.is_dir() { "/" } else { "" };
                    let href = format!("{}/{name}{slash}", target.trim_end_matches('/'));
                    text += &entry(&href, meta.is_dir(), meta.len());
                }
            }
            text += "</d:multistatus>";
            return say(207, "", text.as_bytes(), text.len());
        }
        _ => 405,
    };
    say(status, "", b"", 0)
}

struct Quiet;
impl Watch for Quiet {}

/// A mailbox of a few letters with attachments, in a folder of its own.
struct Computer(PathBuf);
impl Computer {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("skim-pc-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
    fn with_mail() -> Self {
        let pc = Self::new();
        let db = super::tests::mailbox(&pc.0);
        for n in 1..=3 {
            super::tests::arrive(&db, &pc.0, n);
        }
        // Longer than one read.
        let big: Vec<u8> = (0..700_000u32).flat_map(u32::to_le_bytes).collect();
        std::fs::write(pc.0.join("attachments").join("big.bin"), big).unwrap();
        pc
    }
}
impl Drop for Computer {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn code<T>(result: Result<T>) -> &'static str {
    match result {
        Ok(_) => "ok",
        Err(e) => e.code(),
    }
}

fn restored(root: &Place, at: i64, to: &Path) -> i64 {
    assert_eq!(stage(root, at, to, &Quiet).unwrap().missing, 0);
    ready(to).unwrap();
    assert!(matches!(finish(to), Finish::Done));
    let db = crate::db::Db::open(&to.join("skim.db")).unwrap();
    db.with(|conn| conn.query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0)))
        .unwrap()
}

#[test]
fn a_mailbox_goes_to_a_server_and_comes_back() {
    let (server, pc, new) = (Server::start(), Computer::with_mail(), Computer::new());
    let nas = server.home();
    begin(&nas).unwrap();
    let first = run(&pc.0, &nas, &Quiet).unwrap();
    assert_eq!(first.missing, 0);

    // What has not changed is not sent again.
    server.forget();
    let second = run(&pc.0, &nas, &Quiet).unwrap();
    let sent = server.asked("PUT");
    assert!(sent <= 4, "{sent} files");
    assert!(server.own().join(BLOBS).is_dir());

    let found = find(&nas).unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].times[0], second.at);
    assert_eq!(found[0].accounts, ["me@pci.co.id"]);
    assert_eq!(found[0].path, folder_in(&nas).shown());
    assert!(!found[0].path.contains("secret"));
    // The address of the folder itself will do too.
    assert_eq!(find(&folder_in(&nas)).unwrap().len(), 1);

    // On a new computer the backup goes on to where it came from.
    assert_eq!(restored(&folder_in(&nas), second.at, &new.0), 3);
    assert_eq!(
        std::fs::read(new.0.join("attachments").join("big.bin")).unwrap(),
        std::fs::read(pc.0.join("attachments").join("big.bin")).unwrap()
    );
    let db = crate::db::Db::open(&new.0.join("skim.db")).unwrap();
    let kept = |key: &str| {
        db.with(|conn| crate::db::queries::get_setting(conn, key))
            .unwrap()
    };
    assert_eq!(kept(DIR_KEY), Some(nas.shown()));
    assert_eq!(kept(USER_KEY).as_deref(), Some("ann"));
}

#[test]
fn a_line_that_breaks_is_taken_up_where_it_was() {
    let (server, pc) = (Server::start(), Computer::with_mail());
    let nas = server.home();
    begin(&nas).unwrap();
    let at = run(&pc.0, &nas, &Quiet).unwrap().at;
    for whole in [false, true] {
        let new = Computer::new();
        server.moods.whole.store(whole, Ordering::SeqCst);
        server.moods.cut.store(2, Ordering::SeqCst);
        assert_eq!(restored(&folder_in(&nas), at, &new.0), 3, "{whole}");
        assert!(server.moods.cut.load(Ordering::SeqCst) <= 0);
    }
    // And one that breaks every time is no damage to the backup.
    server.moods.cut.store(i64::MAX, Ordering::SeqCst);
    let new = Computer::new();
    assert_eq!(
        code(stage(&folder_in(&nas), at, &new.0, &Quiet)),
        "backup_gone"
    );
    assert_eq!(code(run(&pc.0, &nas, &Quiet)), "backup_gone");
    server.moods.cut.store(0, Ordering::SeqCst);
    run(&pc.0, &nas, &Quiet).unwrap();
}

#[test]
fn every_failure_has_its_reason_and_leaves_the_backups_whole() {
    let (server, pc) = (Server::start(), Computer::with_mail());
    let nas = server.home();
    assert_eq!(code(begin(&server.place("home", "wrong"))), "backup_login");
    assert_eq!(
        code(begin(&server.place("nowhere", "secret"))),
        "backup_address"
    );
    for (status, method, want) in [
        (403, "MKCOL", "backup_denied"),
        (403, "PUT", "backup_denied"),
        (405, "PROPFIND", "backup_address"),
        (302, "", "backup_address"),
        (200, "PROPFIND", "backup_address"),
        (501, "MOVE", "backup_address"),
        (507, "PUT", "backup_full"),
        (503, "", "backup_gone"),
    ] {
        server.refuse(0, status, method);
        assert_eq!(code(begin(&nas)), want, "{status} {method}");
        server.be_good();
        let _ = std::fs::remove_dir_all(server.own());
    }
    begin(&nas).unwrap();
    let first = run(&pc.0, &nas, &Quiet).unwrap().at;

    // Cut short at every place a backup can be.
    let db = crate::db::Db::open(&pc.0.join("skim.db")).unwrap();
    super::tests::arrive(&db, &pc.0, 9);
    for after in [0, 1, 2, 3, 5, 8, 13, 21, 34] {
        for (status, want) in [(401, "backup_login"), (507, "backup_full")] {
            server.refuse(after, status, "");
            let went = code(run(&pc.0, &nas, &Quiet));
            assert!(went == want || went == "ok", "{after}: {went}");
            server.be_good();
        }
    }
    let times = snapshots_in(&folder_in(&nas)).unwrap();
    for at in [first, times[0]] {
        let new = Computer::new();
        assert!(restored(&folder_in(&nas), at, &new.0) >= 3);
    }

    // A moment's weakness is not even noticed.
    server.refuse(3, 503, "PUT");
    std::thread::scope(|all| {
        all.spawn(|| {
            std::thread::sleep(std::time::Duration::from_millis(5));
            server.be_good();
        });
        super::tests::arrive(&db, &pc.0, 10);
        let _ = run(&pc.0, &nas, &Quiet);
    });
    run(&pc.0, &nas, &Quiet).unwrap();

    // Switched off.
    let gone = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let url = address(&format!("http://127.0.0.1:{gone}/home")).unwrap();
    let nas = Place::Dav(Dav::new(url, "ann", "secret", runtime(), || false).unwrap());
    assert_eq!(code(begin(&nas)), "backup_gone");
}

#[test]
fn a_file_the_server_will_not_have_is_left_out() {
    let (server, pc) = (Server::start(), Computer::with_mail());
    let nas = server.home();
    begin(&nas).unwrap();
    let root = folder_in(&nas);
    // Too long for it, as it says.
    server.refuse(0, 413, "PUT");
    let mut file = std::fs::File::open(pc.0.join("attachments").join("big.bin")).unwrap();
    let e = root
        .put("blobs/x", "blobs/x.part", Source::File(&mut file), |_| {
            Ok(true)
        })
        .unwrap_err();
    assert!(is_refused(&e) && refusal(&e).is_some());
    let mut there = HashMap::new();
    let path = pc.0.join("attachments").join("big.bin");
    assert!(matches!(put_file(&path, &root, &mut there), Ok(Put::Not)));
    server.be_good();
    assert!(matches!(
        put_file(&path, &root, &mut there),
        Ok(Put::There(..))
    ));
}

#[test]
fn old_backups_go_from_a_server_too() {
    let (server, pc) = (Server::start(), Computer::with_mail());
    let nas = server.home();
    begin(&nas).unwrap();
    let root = folder_in(&nas);
    write_marker(&root, Vec::new(), Vec::new()).unwrap();
    let at = run(&pc.0, &nas, &Quiet).unwrap().at;
    let list = std::fs::read(server.own().join(snapshot(at))).unwrap();
    for day in 1..40 {
        std::fs::write(server.own().join(snapshot(at - day * 86_400)), &list).unwrap();
    }
    let old = server.own().join(blob(&"cd".repeat(32)));
    std::fs::create_dir_all(old.parent().unwrap()).unwrap();
    std::fs::write(&old, b"of none").unwrap();
    std::fs::write(server.own().join(BLOBS).join("x.part"), b"half").unwrap();
    run(&pc.0, &nas, &Quiet).unwrap();
    assert!(!old.exists() && !server.own().join(BLOBS).join("x.part").exists());
    assert!(snapshots_in(&root).unwrap().len() < 14);
}

#[test]
fn an_address_is_taken_the_way_people_write_it() {
    let read = |typed: &str| address(typed).map(|url| url.to_string());
    for (typed, want) in [
        ("nas:5006/backup", "https://nas:5006/backup/"),
        (
            " https://nas.x.com:5006/home/ ",
            "https://nas.x.com:5006/home/",
        ),
        ("nas.x.com", "https://nas.x.com/"),
        ("\\\\nas\\mail backup", "https://nas/mail%20backup/"),
        ("https://nas/備份?x=1#y", "https://nas/%E5%82%99%E4%BB%BD/"),
    ] {
        assert_eq!(read(typed).as_deref(), Some(want), "{typed}");
    }
    for typed in [
        "",
        "http://nas/backup",
        "ftp://nas/",
        "https://",
        "https://ann:secret@nas/",
        "ann@nas/",
    ] {
        assert_eq!(read(typed), None, "{typed}");
    }
}

/// Two backups with a day's changes between them, and the guard over a new
/// folder gone.
fn two_backups(server: &Server, pc: &Computer) -> [i64; 2] {
    let nas = server.home();
    begin(&nas).unwrap();
    write_marker(&folder_in(&nas), Vec::new(), Vec::new()).unwrap();
    let made = run(&pc.0, &nas, &Quiet).unwrap().at;
    // Only the last one of a day is kept.
    let first = made - 3 * 86_400;
    let list = |at| server.own().join(snapshot(at));
    std::fs::rename(list(made), list(first)).unwrap();
    write_marker(&folder_in(&nas), Vec::new(), vec![first]).unwrap();
    let db = crate::db::Db::open(&pc.0.join("skim.db")).unwrap();
    for n in 20..60 {
        super::tests::arrive(&db, &pc.0, n);
    }
    [first, run(&pc.0, &nas, &Quiet).unwrap().at]
}

/// The first of them, and the last there is now.
fn both_are_whole(server: &Server, backups: [i64; 2]) {
    server.straight();
    let root = folder_in(&server.home());
    for at in [backups[0], snapshots_in(&root).unwrap()[0]] {
        let new = Computer::new();
        restored(&root, at, &new.0);
    }
}

fn swap(body: &mut Vec<u8>, from: &str, to: &str) {
    *body = String::from_utf8_lossy(body).replace(from, to).into_bytes();
}

#[test]
fn nothing_is_thrown_away_on_the_word_of_an_odd_answer() {
    let html = b"<html>Please sign in to the guest network</html>".to_vec();
    type Odd = (&'static str, Twist);
    let page = html.clone();
    let odd: Vec<Odd> = vec![
        (
            "no lengths",
            Box::new(|method, _, _, body| {
                if method == "PROPFIND" {
                    swap(body, "<d:getcontentlength>", "<d:x>");
                    swap(body, "</d:getcontentlength>", "</d:x>");
                }
            }),
        ),
        (
            "lengths it does not know",
            Box::new(|method, target, _, body| {
                if method == "PROPFIND" && target.contains("/blobs/") {
                    swap(body, "200 OK", "404 Not Found");
                }
            }),
        ),
        (
            "a page in place of every file",
            Box::new(move |method, _, status, body| {
                if method == "GET" {
                    *status = 200;
                    *body = page.clone();
                }
            }),
        ),
        (
            "a page in place of the lists",
            Box::new(move |method, target, _, body| {
                if method == "GET" && target.contains(".json.gz") && !target.ends_with(".part") {
                    *body = html.clone();
                }
            }),
        ),
        (
            "a list that breaks off",
            Box::new(|method, _, _, body| {
                if method == "PROPFIND" {
                    let text = String::from_utf8_lossy(body).into_owned();
                    let end = text.rfind("<d:response>").unwrap_or(0);
                    *body = text.as_bytes()[..end].to_vec();
                }
            }),
        ),
        (
            "a list of something else",
            Box::new(|method, _, _, body| {
                if method == "PROPFIND" {
                    *body = b"<?xml version=\"1.0\"?><d:multistatus xmlns:d=\"DAV:\"/>".to_vec();
                }
            }),
        ),
        (
            "moved, but not",
            Box::new(|method, _, status, _| {
                if method == "MOVE" {
                    *status = 207;
                }
            }),
        ),
        (
            "there, but not",
            Box::new(|method, target, _, body| {
                if method == "PROPFIND" && target.ends_with(MARKER) {
                    swap(
                        body,
                        "<d:propstat>",
                        "<d:status>HTTP/1.1 404 No</d:status><d:propstat>",
                    );
                }
            }),
        ),
    ];
    std::thread::scope(|all| {
        for (what, twist) in odd {
            all.spawn(move || {
                let (server, pc) = (Server::start(), Computer::with_mail());
                let backups = two_backups(&server, &pc);
                server.twist(twist);
                let root = folder_in(&server.home());
                // On every day, so that each piece has its turn.
                let there = lengths(&root).unwrap_or_default();
                for day in 0..ROUNDS {
                    let _ = look_over_on(&root, &mut there.clone(), &Quiet, day);
                }
                let _ = run(&pc.0, &server.home(), &Quiet);
                both_are_whole(&server, backups);
                println!("{what}");
            });
        }
    });
}

fn lengths(root: &Place) -> std::io::Result<HashMap<String, u64>> {
    let all = blobs_in(root)?.into_iter();
    Ok(all.filter_map(|(name, size)| Some((name, size?))).collect())
}

#[test]
fn a_piece_that_went_bad_on_the_server_is_found_and_written_again() {
    let (server, pc) = (Server::start(), Computer::with_mail());
    let backups = two_backups(&server, &pc);
    let root = folder_in(&server.home());
    let hash = &read_manifest(&root, backups[1]).unwrap().db[0];
    for rot in [&b"rot"[..], b""] {
        std::fs::write(server.own().join(blob(&format!("{hash}.z"))), rot).unwrap();
        let there = lengths(&root).unwrap();
        for day in 0..ROUNDS {
            look_over_on(&root, &mut there.clone(), &Quiet, day).unwrap();
        }
        assert!(!server.own().join(blob(&format!("{hash}.z"))).exists());
        run(&pc.0, &server.home(), &Quiet).unwrap();
        both_are_whole(&server, backups);
    }
}

#[test]
fn a_server_that_lost_the_marker_still_has_the_backups() {
    let (server, pc) = (Server::start(), Computer::with_mail());
    let backups = two_backups(&server, &pc);
    std::fs::remove_file(server.own().join(MARKER)).unwrap();
    let found = find(&server.home()).unwrap();
    assert_eq!(found.len(), 1);
    assert!(!found[0].computer.is_empty() && found[0].times.len() == 2);
    run(&pc.0, &server.home(), &Quiet).unwrap();
    assert!(server.own().join(MARKER).exists());
    both_are_whole(&server, backups);
}

#[test]
fn a_move_whose_answer_is_lost_has_still_been_made() {
    let (server, pc) = (Server::start(), Computer::with_mail());
    let lost = Mutex::new(HashMap::<String, u32>::new());
    server.twist(move |method, target, status, _| {
        if method == "MOVE" {
            let mut lost = lost.lock().unwrap();
            let times = lost.entry(target.to_string()).or_default();
            *times += 1;
            if *times == 1 {
                *status = 503;
            }
        }
    });
    let backups = two_backups(&server, &pc);
    both_are_whole(&server, backups);
}

#[test]
fn a_server_that_says_nothing_is_not_waited_for_when_stopped() {
    static STOP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let _open = std::thread::spawn(move || listener.incoming().flatten().collect::<Vec<_>>());
    let url = address(&format!("http://127.0.0.1:{port}/home")).unwrap();
    let nas = Dav::new(url, "ann", "secret", runtime(), || {
        STOP.load(Ordering::SeqCst)
    });
    let nas = Place::Dav(nas.unwrap());
    std::thread::spawn(|| {
        std::thread::sleep(std::time::Duration::from_millis(300));
        STOP.store(true, Ordering::SeqCst);
    });
    let begun = std::time::Instant::now();
    assert_eq!(code(begin(&nas)), "backup_stopped");
    assert!(begun.elapsed() < std::time::Duration::from_secs(2));
    STOP.store(false, Ordering::SeqCst);
    assert_eq!(code(begin(&nas)), "backup_gone");
}

#[test]
fn what_two_makers_answer_is_read_alike() {
    let base = address("https://nas/home").unwrap();
    // Apache: other prefixes, a slash missing, two kinds of names.
    let text = br#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:" xmlns:ns0="DAV:">
<D:response xmlns:lp1="DAV:"><D:href>/home/</D:href>
<D:propstat><D:prop><lp1:resourcetype><D:collection/></lp1:resourcetype></D:prop>
<D:status>HTTP/1.1 200 OK</D:status></D:propstat>
<D:propstat><D:prop><g0:getcontentlength/></D:prop>
<D:status>HTTP/1.1 404 Not Found</D:status></D:propstat></D:response>
<D:response><D:href>https://nas/home/ShibaMail_%E5%BB%A0_a%26b</D:href>
<D:propstat><D:prop><D:resourcetype><D:collection/></D:resourcetype></D:prop>
<D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>
<D:response><D:href>/home/a&amp;b.txt</D:href>
<D:propstat><D:prop><D:resourcetype/><D:getcontentlength>12</D:getcontentlength></D:prop>
<D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>
</D:multistatus>"#;
    let all = super::place::read_list(text, &base).unwrap();
    assert_eq!(
        all,
        [
            ("ShibaMail_廠_a&b".to_string(), true, None),
            ("a&b.txt".to_string(), false, Some(12)),
        ]
    );
}

#[test]
fn a_download_that_stands_still_can_be_stopped() {
    static STOP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let mut open = Vec::new();
        for mut stream in listener.incoming().flatten() {
            // Not before it has been asked.
            let _ = stream.read(&mut [0; 4096]);
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nhalf");
            open.push(stream);
        }
    });
    let url = address(&format!("http://127.0.0.1:{port}/home")).unwrap();
    let stop = || STOP.load(Ordering::SeqCst);
    let nas = Place::Dav(Dav::new(url, "ann", "secret", runtime(), stop).unwrap());
    std::thread::spawn(|| {
        std::thread::sleep(std::time::Duration::from_millis(500));
        STOP.store(true, Ordering::SeqCst);
    });
    let (tell, told) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut text = Vec::new();
        let read = nas
            .open("x")
            .and_then(|mut file| file.read_to_end(&mut text));
        let _ = tell.send(read.map_err(outside).map_err(|e| e.code()));
    });
    let read = told.recv_timeout(std::time::Duration::from_secs(10));
    assert_eq!(read.unwrap(), Err("backup_stopped"));
}

#[test]
fn what_was_sent_before_one_file_failed_stays_for_the_next_time() {
    let (server, pc) = (Server::start(), Computer::with_mail());
    two_backups(&server, &pc);
    let db = crate::db::Db::open(&pc.0.join("skim.db")).unwrap();
    for n in 100..130 {
        super::tests::arrive(&db, &pc.0, n);
    }
    let before = blobs_in(&folder_in(&server.home())).unwrap().len();
    server.refuse(20, 500, "PUT");
    assert_eq!(code(run(&pc.0, &server.home(), &Quiet)), "backup_io");
    server.be_good();
    assert!(blobs_in(&folder_in(&server.home())).unwrap().len() >= before + 20);
}

/// Against real servers: `DAV_URL`, `DAV_USER`, `DAV_PASSWORD`.
#[test]
#[ignore = "needs a server"]
fn a_real_server() {
    let of = |key: &str| std::env::var(key).unwrap();
    let url = address(&of("DAV_URL")).unwrap();
    let nas = Place::Dav(
        Dav::new(url, &of("DAV_USER"), &of("DAV_PASSWORD"), runtime(), || {
            false
        })
        .unwrap(),
    );
    let (pc, new) = (Computer::with_mail(), Computer::new());
    begin(&nas).unwrap();
    run(&pc.0, &nas, &Quiet).unwrap();
    let at = run(&pc.0, &nas, &Quiet).unwrap().at;
    assert_eq!(find(&nas).unwrap()[0].times[0], at);
    assert_eq!(restored(&folder_in(&nas), at, &new.0), 3);
}
