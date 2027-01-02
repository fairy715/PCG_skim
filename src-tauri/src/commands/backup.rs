//! The automatic backup, as the window sees it (fork addition): which folder,
//! how it went, and the way back. What a backup is made of is in
//! [`crate::backup`].

use crate::backup::{self, Done, Found, Place};
use crate::db::{queries, Db};
use crate::error::{Result, SkimError};
use crate::state::AppState;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;
use tauri::{AppHandle, Emitter, Manager, State};

const HOUR: i64 = 3600;
/// A backup is due this long after the last: a little under a day, so that it
/// does not wander to a later hour every day.
const EVERY: i64 = 20 * HOUR;
/// Past this it no longer waits for the user to be away.
const OVERDUE: i64 = 2 * 24 * HOUR;
/// How long a folder that could not be written to is left alone.
const AGAIN: i64 = HOUR;
/// Without a backup for this long, the user is told.
const TELL_AFTER: i64 = 7 * 24 * HOUR;
/// What only the user can put right. It is not tried again every hour: a NAS
/// shuts out who comes too often with the wrong password.
const LOGIN: &str = "backup_login";
/// After weeks away the next one gets this long to succeed first.
const GRACE: std::time::Duration = std::time::Duration::from_secs(3 * 3600);
/// Nobody at the keyboard for this long.
const AWAY_SECS: u64 = 300;

/// The one backup or restore that is running.
struct Job {
    running: AtomicBool,
    stop: AtomicBool,
    /// Told to stop by the app and not by the user, who has picked another
    /// folder.
    aside: AtomicBool,
    done: AtomicU64,
    total: AtomicU64,
}
static JOB: Job = Job {
    running: AtomicBool::new(false),
    stop: AtomicBool::new(false),
    aside: AtomicBool::new(false),
    done: AtomicU64::new(0),
    total: AtomicU64::new(0),
};

struct Running(AppHandle);
impl Running {
    /// `None` while another is at it.
    fn start(app: &AppHandle) -> Option<Self> {
        if JOB.running.swap(true, Ordering::SeqCst) {
            return None;
        }
        JOB.stop.store(false, Ordering::SeqCst);
        JOB.aside.store(false, Ordering::SeqCst);
        JOB.done.store(0, Ordering::SeqCst);
        JOB.total.store(0, Ordering::SeqCst);
        let _ = app.emit("backup:updated", json!({}));
        Some(Self(app.clone()))
    }
}
impl Drop for Running {
    fn drop(&mut self) {
        JOB.running.store(false, Ordering::SeqCst);
        let _ = self.0.emit("backup:updated", json!({}));
    }
}
impl backup::Watch for Running {
    fn at(&self, done: u64, total: u64) {
        let share = |done: u64| (done * 100).checked_div(total).unwrap_or(0);
        let before = JOB.done.swap(done, Ordering::Relaxed);
        JOB.total.store(total, Ordering::Relaxed);
        if share(before) != share(done) {
            let _ = self.0.emit("backup:updated", json!({}));
        }
    }
    fn stopped(&self) -> bool {
        JOB.stop.load(Ordering::Relaxed)
    }
}

/// Whether a restore is being put together: an update must not cut it short.
/// (A backup goes on from where it was.)
pub fn is_restoring() -> bool {
    RESTORING.load(Ordering::Relaxed)
}
static RESTORING: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Default, Clone)]
struct Saved {
    dir: Option<String>,
    user: String,
    since: i64,
    last: Option<i64>,
    error: Option<String>,
    tried: i64,
    stopped: i64,
    missing: i64,
}

fn saved(conn: &rusqlite::Connection) -> rusqlite::Result<Saved> {
    let number = |key| -> rusqlite::Result<Option<i64>> {
        Ok(queries::get_setting(conn, key)?.and_then(|v| v.parse().ok()))
    };
    Ok(Saved {
        dir: queries::get_setting(conn, backup::DIR_KEY)?.filter(|d| !d.is_empty()),
        user: queries::get_setting(conn, backup::USER_KEY)?.unwrap_or_default(),
        since: number(backup::SINCE_KEY)?.unwrap_or(0),
        last: number(backup::LAST_KEY)?,
        error: queries::get_setting(conn, backup::ERROR_KEY)?.filter(|e| !e.is_empty()),
        tried: number(backup::TRIED_KEY)?.unwrap_or(0),
        stopped: number(backup::STOPPED_KEY)?.unwrap_or(0),
        missing: number(backup::MISSING_KEY)?.unwrap_or(0),
    })
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupStatus {
    /// The folder the user picked; `null` while there is no backup.
    dir: Option<String>,
    /// Who signs in there, if it is on a NAS.
    user: String,
    /// Unix seconds of the last backup.
    last: Option<i64>,
    /// Why the last try failed, as the code of the error.
    error: Option<String>,
    /// It has failed for so long that the user is to know.
    overdue: bool,
    /// The folder is on the disk the mail is on.
    same_disk: bool,
    /// Attachments the last one could not read.
    missing: i64,
    running: bool,
    /// What is running is a restore.
    restoring: bool,
    /// It has been told to stop, and has yet to come to a place where it can.
    stopping: bool,
    /// 0 to 100.
    percent: u64,
}

#[tauri::command]
pub async fn backup_status(state: State<'_, AppState>) -> Result<BackupStatus> {
    let s = state.db.read("backup_status", |conn| saved(conn)).await?;
    let now = chrono::Utc::now().timestamp();
    let (data, dir) = (state.data_dir.clone(), s.dir.clone());
    let same_disk = match dir {
        Some(dir) if !backup::is_dav(&dir) => {
            tokio::task::spawn_blocking(move || on_the_same_disk(&data, Path::new(&dir))).await?
        }
        _ => false,
    };
    Ok(BackupStatus {
        overdue: is_overdue(&s, now, UP_SINCE.get_or_init(Instant::now).elapsed()),
        dir: s.dir,
        user: s.user,
        last: s.last,
        error: s.error,
        same_disk,
        missing: s.missing,
        running: JOB.running.load(Ordering::SeqCst),
        restoring: is_restoring(),
        stopping: JOB.stop.load(Ordering::SeqCst),
        percent: (JOB.done.load(Ordering::Relaxed) * 100)
            .checked_div(JOB.total.load(Ordering::Relaxed))
            .unwrap_or(0),
    })
}

static UP_SINCE: OnceLock<Instant> = OnceLock::new();

/// Whether there has been no backup for so long that the user is to know, for
/// whatever reason: a computer switched off in the middle of every one leaves
/// no error either.
fn is_overdue(s: &Saved, now: i64, up: std::time::Duration) -> bool {
    // A time to come is that of a clock that was wrong.
    let last = s.last.filter(|t| *t <= now).unwrap_or(0);
    let since = if s.since <= now { s.since } else { 0 };
    s.dir.is_some() && now - last.max(since) > TELL_AFTER && (s.error.is_some() || up >= GRACE)
}

/// A folder OneDrive keeps is on this disk and elsewhere.
fn on_the_same_disk(data_dir: &Path, dir: &Path) -> bool {
    let synced = ["OneDrive", "OneDriveCommercial", "OneDriveConsumer"]
        .iter()
        .filter_map(std::env::var_os)
        .any(|root| !root.is_empty() && dir.starts_with(root));
    !synced && backup::same_disk(data_dir, dir) == Some(true)
}

/// A folder on a NAS, as the user types it in.
#[derive(Deserialize)]
pub struct Nas {
    address: String,
    user: String,
    password: String,
}

/// To be called on the runtime, which then makes the requests.
fn on_nas(address: &str, user: &str, password: &str) -> Result<Place> {
    let url = backup::address(address)
        .ok_or_else(|| SkimError::other("backup_address", "this is no https address"))?;
    let runtime = tokio::runtime::Handle::current();
    let stop = || JOB.running.load(Ordering::Relaxed) && JOB.stop.load(Ordering::Relaxed);
    let nas = backup::Dav::new(url, user.trim(), password, runtime, stop)?;
    Ok(Place::Dav(nas))
}

/// The place that is in the settings.
fn saved_place(s: &Saved) -> Result<Option<Place>> {
    let Some(dir) = &s.dir else {
        return Ok(None);
    };
    if !backup::is_dav(dir) {
        return Ok(Some(Path::new(dir).into()));
    }
    let password = crate::secrets::get(backup::PASSWORD)?
        .ok_or_else(|| SkimError::other(LOGIN, "there is no password for the NAS"))?;
    on_nas(dir, &s.user, &password).map(Some)
}

/// What the user typed, or else a folder they pick now.
async fn typed_or_picked(app: &AppHandle, nas: Option<&Nas>) -> Result<Option<Place>> {
    match nas {
        Some(nas) => on_nas(&nas.address, &nas.user, &nas.password).map(Some),
        None => pick(app).await,
    }
}

async fn pick(app: &AppHandle) -> Result<Option<Place>> {
    use tauri_plugin_dialog::DialogExt;
    let dialog = app.dialog().file();
    let picked = tokio::task::spawn_blocking(move || dialog.blocking_pick_folder()).await?;
    picked
        .map(|p| {
            p.into_path()
                .map(Place::Folder)
                .map_err(|e| SkimError::other("io", e.to_string()))
        })
        .transpose()
}

/// Let the user pick the folder, or take the one on a NAS they typed in, and
/// make the first backup. `false` when they did not pick one.
#[tauri::command]
pub async fn choose_backup_folder(
    app: AppHandle,
    state: State<'_, AppState>,
    nas: Option<Nas>,
) -> Result<bool> {
    not_restoring()?;
    let Some(mut place) = typed_or_picked(&app, nas.as_ref()).await? else {
        return Ok(false);
    };
    // The folder of an earlier backup itself: the one it is in was meant.
    if place.name() == Some(backup::folder_name()) {
        place = place.parent().unwrap_or(place);
    }
    if matches!(&place, Place::Folder(dir) if dir.starts_with(&state.data_dir)) {
        return Err(SkimError::other(
            "backup_inside",
            "the folder is where the mail itself is",
        ));
    }
    // The one into the folder there was.
    stop_and_wait().await?;
    let made = place.clone();
    tokio::task::spawn_blocking(move || backup::begin(&made)).await??;
    match &nas {
        Some(nas) => crate::secrets::set(backup::PASSWORD, &nas.password)?,
        None => {
            let _ = crate::secrets::delete(backup::PASSWORD);
        }
    }
    let (dir, user) = (place.shown(), place.user().unwrap_or("").to_string());
    state
        .db
        .call(move |conn| {
            let tx = conn.transaction()?;
            let now = chrono::Utc::now().timestamp().to_string();
            for key in backup::KEYS {
                tx.execute("DELETE FROM settings WHERE key = ?1", [key])?;
            }
            queries::set_setting(&tx, backup::DIR_KEY, &dir)?;
            queries::set_setting(&tx, backup::USER_KEY, &user)?;
            queries::set_setting(&tx, backup::SINCE_KEY, &now)?;
            tx.commit()
        })
        .await?;
    tauri::async_runtime::spawn(async move {
        let _ = back_up(&app, false).await;
    });
    Ok(true)
}

/// No more backups. Those that are there stay.
#[tauri::command]
pub async fn turn_backup_off(app: AppHandle, state: State<'_, AppState>) -> Result<()> {
    not_restoring()?;
    JOB.stop.store(true, Ordering::SeqCst);
    state
        .db
        .call(|conn| {
            for key in backup::KEYS {
                conn.execute("DELETE FROM settings WHERE key = ?1", [key])?;
            }
            Ok(())
        })
        .await?;
    let _ = crate::secrets::delete(backup::PASSWORD);
    let _ = app.emit("backup:updated", json!({}));
    Ok(())
}

#[tauri::command]
pub async fn backup_now(app: AppHandle) -> Result<()> {
    back_up(&app, false).await
}

/// Stop the backup or the restore that is running.
#[tauri::command]
pub fn stop_backup(app: AppHandle) {
    JOB.stop.store(true, Ordering::SeqCst);
    let _ = app.emit("backup:updated", json!({}));
}

fn not_restoring() -> Result<()> {
    if is_restoring() {
        return Err(SkimError::other("backup_busy", "a restore is running"));
    }
    Ok(())
}

/// Stop the backup that is running, if one is, and wait until it has.
async fn stop_and_wait() -> Result<()> {
    // Copying a large mailbox cannot be stopped in the middle.
    for _ in 0..6000 {
        if !JOB.running.load(Ordering::SeqCst) {
            return Ok(());
        }
        JOB.aside.store(true, Ordering::SeqCst);
        JOB.stop.store(true, Ordering::SeqCst);
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    Err(SkimError::other("backup_busy", "a backup is running"))
}

/// Back up into the folder the user picked, and note how it went. Quietly:
/// behind everything else the computer does.
async fn back_up(app: &AppHandle, quietly: bool) -> Result<()> {
    let Some(running) = Running::start(app) else {
        return Ok(());
    };
    let state = app.state::<AppState>();
    let s = state.db.read("backup_dir", |conn| saved(conn)).await?;
    let Some(dir) = s.dir.clone() else {
        return Ok(());
    };
    let picked = match saved_place(&s) {
        Ok(Some(picked)) => picked,
        Ok(None) => return Ok(()),
        Err(e) => {
            let result = Err(e);
            note(&state.db, dir, &result).await?;
            return result.map(|_| ());
        }
    };
    let data_dir = state.data_dir.clone();
    let (result, _running) = tokio::task::spawn_blocking(move || {
        let _behind = quietly.then(Behind::start);
        (backup::run(&data_dir, &picked, &running), running)
    })
    .await?;
    note(&state.db, dir, &result).await?;
    result.map(|_| ())
}

async fn note(db: &Db, dir: String, result: &Result<Done>) -> Result<()> {
    let mut stopped = false;
    let (done, error) = match result {
        Ok(done) => (Some(*done), None),
        // Nothing went wrong.
        Err(e) if e.code() == "backup_stopped" => {
            stopped = true;
            (None, None)
        }
        Err(e) => {
            crate::append_log("skim-backup.log", &format!("{}: {e}", e.code()));
            (None, Some(e.code()))
        }
    };
    db.call(move |conn| {
        // Another folder has been picked meanwhile.
        if saved(conn)?.dir.as_deref() != Some(&dir) {
            return Ok(());
        }
        let now = chrono::Utc::now().timestamp().to_string();
        if stopped && JOB.aside.load(Ordering::SeqCst) {
            return Ok(());
        }
        if stopped {
            return queries::set_setting(conn, backup::STOPPED_KEY, &now);
        }
        queries::set_setting(conn, backup::TRIED_KEY, &now)?;
        if let Some(done) = done {
            queries::set_setting(conn, backup::LAST_KEY, &now)?;
            queries::set_setting(conn, backup::MISSING_KEY, &done.missing.to_string())?;
        }
        queries::set_setting(conn, backup::ERROR_KEY, error.unwrap_or(""))
    })
    .await
}

/// Whether a backup is to begin now.
fn is_due(s: &Saved, now: i64, away: bool) -> bool {
    // A time to come is that of a clock that was wrong, and has passed.
    let ago = |at: i64| if at > now { i64::MAX } else { now - at };
    let waited = ago(s.last.unwrap_or(0));
    s.dir.is_some()
        && waited >= EVERY
        && ago(s.stopped) >= EVERY
        && match s.error.as_deref() {
            None => true,
            // Nothing makes room by itself within the hour.
            Some("backup_full" | LOGIN) => ago(s.tried) >= EVERY,
            Some(_) => ago(s.tried) >= AGAIN,
        }
        && (away || waited >= OVERDUE)
}

/// Once a day, at a moment nobody is at the computer if there is one.
pub async fn daily(app: AppHandle) {
    UP_SINCE.get_or_init(Instant::now);
    // Starting up, and the first sync, come first.
    let mut wait = 300;
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
        wait = 600;
        let state = app.state::<AppState>();
        let Ok(s) = state.db.read("backup_due", |conn| saved(conn)).await else {
            continue;
        };
        let away = super::settings::idle_secs() >= AWAY_SECS;
        if is_due(&s, chrono::Utc::now().timestamp(), away) {
            let _ = back_up(&app, true).await;
        }
    }
}

/// While there is one, this thread's reading, writing and reckoning wait for
/// everything else on the computer.
struct Behind;
impl Behind {
    fn start() -> Self {
        #[cfg(windows)]
        {
            use windows::Win32::System::Threading as t;
            // SAFETY: changes the priority of this thread alone.
            let _ = unsafe {
                t::SetThreadPriority(t::GetCurrentThread(), t::THREAD_MODE_BACKGROUND_BEGIN)
            };
        }
        Self
    }
}
impl Drop for Behind {
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            use windows::Win32::System::Threading as t;
            // SAFETY: as above.
            let _ = unsafe {
                t::SetThreadPriority(t::GetCurrentThread(), t::THREAD_MODE_BACKGROUND_END)
            };
        }
    }
}

/// Let the user pick where backups are, or look on the NAS they typed in, or
/// (`here`) where this computer's go. Lists those found; `null` when they did
/// not pick.
#[tauri::command]
pub async fn find_backups(
    app: AppHandle,
    state: State<'_, AppState>,
    nas: Option<Nas>,
    here: bool,
) -> Result<Option<Vec<Found>>> {
    let place = if here {
        saved_place(&state.db.read("backup_dir", |conn| saved(conn)).await?)?
    } else {
        typed_or_picked(&app, nas.as_ref()).await?
    };
    let Some(place) = place else {
        return Ok(None);
    };
    let found = tokio::task::spawn_blocking(move || backup::find(&place)).await??;
    let places = found.iter().map(|f| f.place.clone()).collect();
    *OFFERED.lock().unwrap_or_else(|e| e.into_inner()) = places;
    Ok(Some(found))
}

/// The backups last found in a folder the user picked: only these are
/// restored. A path from anywhere else would be the word of a script.
static OFFERED: Mutex<Vec<Place>> = Mutex::new(Vec::new());

/// A letter on its way or being written would be left behind in the mailbox
/// that is set aside.
async fn nothing_half_done(app: &AppHandle) -> Result<()> {
    let state = app.state::<AppState>();
    let waiting = state
        .db
        .read("letters_waiting", |conn| backup::letters_waiting(conn))
        .await?;
    let writing = app
        .webview_windows()
        .keys()
        .any(|label| label.starts_with("compose-"));
    if waiting || writing {
        return Err(SkimError::other(
            "backup_letters",
            "letters are not out yet",
        ));
    }
    Ok(())
}

/// Put a backup together and start again with it. Returns only if that failed.
#[tauri::command]
pub async fn restore_backup(
    app: AppHandle,
    state: State<'_, AppState>,
    path: String,
    at: i64,
) -> Result<()> {
    struct Restoring(AppHandle);
    impl Drop for Restoring {
        fn drop(&mut self) {
            RESTORING.store(false, Ordering::Relaxed);
            let _ = self.0.emit("backup:updated", json!({}));
        }
    }
    let offered = OFFERED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|place| place.shown() == path)
        .cloned();
    let Some(root) = offered else {
        return Err(SkimError::other("backup_io", "not a backup that was found"));
    };
    nothing_half_done(&app).await?;
    let Some(running) = Running::start(&app) else {
        return Err(SkimError::other("backup_busy", "a backup is running"));
    };
    RESTORING.store(true, Ordering::Relaxed);
    let _restoring = Restoring(app.clone());
    let _ = app.emit("backup:updated", json!({}));
    let data_dir = state.data_dir.clone();
    let (result, _running) = tokio::task::spawn_blocking(move || {
        let result = backup::stage(&root, at, &data_dir, &running);
        ((result, root), running)
    })
    .await?;
    let (result, root) = result;
    let staged = result.inspect_err(|e| {
        crate::append_log("skim-backup.log", &format!("restore: {}: {e}", e.code()));
    })?;
    if staged.missing > 0 {
        crate::append_log(
            "skim-backup.log",
            &format!("restored without {} files", staged.missing),
        );
    }
    // No account here has them: left from one that was removed, or meant to
    // be taken for one.
    for id in &staged.strangers {
        let _ = crate::secrets::delete(&crate::secrets::mail_key(id));
        let _ = crate::secrets::delete(&crate::directory::password_key(id));
    }
    // Nothing is to go out, or come in, on the way: it would be in the
    // mailbox that is set aside.
    crate::mail::pst_import::pause_all().await;
    let ids: Vec<String> = {
        let engines = state.engines.lock().await;
        for handle in engines.values() {
            handle.stop();
        }
        engines.keys().cloned().collect()
    };
    let _ = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        for id in &ids {
            drop(crate::mail::turn(id).await);
        }
    })
    .await;
    // It took a while: something may have been written meanwhile, or the user
    // thought better of it.
    let on = nothing_half_done(&app).await.and_then(|()| {
        if JOB.stop.load(Ordering::SeqCst) {
            return Err(SkimError::other("backup_stopped", "stopped"));
        }
        backup::ready(&state.data_dir)
    });
    if let Err(e) = on {
        backup::call_off(&state.data_dir);
        crate::mail::spawn_all(&app).await?;
        return Err(e);
    }
    if let (true, Some(password)) = (staged.goes_on, root.password()) {
        // Without it the next backup asks, which is no reason to stop here.
        let _ = crate::secrets::set(backup::PASSWORD, password);
    }
    app.restart()
}

/// What a restore did (`{at, same, missing}`, or `{failed}`), until the user
/// has seen it.
#[tauri::command]
pub async fn restored_from(
    state: State<'_, AppState>,
    seen: bool,
) -> Result<Option<serde_json::Value>> {
    state
        .db
        .call(move |conn| {
            let at = queries::get_setting(conn, backup::RESTORED_KEY)?;
            if seen {
                conn.execute(
                    "DELETE FROM settings WHERE key = ?1",
                    [backup::RESTORED_KEY],
                )?;
            }
            Ok(at.and_then(|v| serde_json::from_str(&v).ok()))
        })
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_backup_waits_a_day_and_for_nobody_to_be_there() {
        let now = 1_000_000_000;
        let s = |last: Option<i64>, error: Option<&str>, tried| Saved {
            dir: Some("N:\\".into()),
            since: now - 90 * 24 * HOUR,
            last,
            error: error.map(Into::into),
            tried,
            ..Default::default()
        };
        assert!(!is_due(&Saved::default(), now, true), "no folder");
        assert!(!is_due(&s(Some(now - 19 * HOUR), None, 0), now, true));
        assert!(is_due(&s(Some(now - 21 * HOUR), None, 0), now, true));
        assert!(!is_due(&s(Some(now - 21 * HOUR), None, 0), now, false));
        assert!(is_due(&s(Some(now - 49 * HOUR), None, 0), now, false));
        // A drive that is not there is not asked every ten minutes.
        let gone = Some("backup_gone");
        assert!(!is_due(&s(None, gone, now - 600), now, true));
        assert!(is_due(&s(None, gone, now - 2 * HOUR), now, true));
        // Stopped by the user: not again the next minute.
        let mut stopped = s(Some(now - 72 * HOUR), None, 0);
        stopped.stopped = now - 600;
        assert!(!is_due(&stopped, now, true) && !is_due(&stopped, now, false));
        stopped.stopped = now - 21 * HOUR;
        assert!(is_due(&stopped, now, false));
        // A wrong password is not tried until the NAS shuts the door.
        let login = |tried| Saved {
            error: Some(LOGIN.into()),
            ..s(Some(now - 72 * HOUR), None, tried)
        };
        assert!(!is_due(&login(now - 19 * HOUR), now, true));
        assert!(is_due(&login(now - 20 * HOUR), now, true));
        // The clock was years ahead once.
        assert!(is_due(&s(Some(now + 9999 * HOUR), None, 0), now, true));
        assert!(is_due(&s(None, gone, now + 9999 * HOUR), now, true));
    }

    #[test]
    fn a_week_without_a_backup_is_told_whatever_the_reason() {
        let (now, day) = (1_000_000_000, 24 * HOUR);
        let hour = std::time::Duration::from_secs(3600);
        let mut s = Saved {
            dir: Some("N:\\".into()),
            since: now - 30 * day,
            last: Some(now - 8 * day),
            ..Default::default()
        };
        // Back from a holiday: the next one has yet to be tried.
        assert!(!is_overdue(&s, now, hour));
        assert!(is_overdue(&s, now, 4 * hour), "cut short every time");
        s.error = Some("backup_gone".into());
        assert!(is_overdue(&s, now, hour));
        s.last = Some(now - 6 * day);
        assert!(!is_overdue(&s, now, 4 * hour));
        s.last = Some(now + 999 * day);
        assert!(is_overdue(&s, now, hour), "the clock was ahead");
        s.since = now - day;
        assert!(!is_overdue(&s, now, 4 * hour), "only just picked");
    }
}
