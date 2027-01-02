//! The automatic backup, as the window sees it (fork addition): which folder,
//! how it went, and the way back. What a backup is made of is in
//! [`crate::backup`].

use crate::backup::{self, Found};
use crate::db::{queries, Db};
use crate::error::{Result, SkimError};
use crate::state::AppState;
use serde::Serialize;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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
/// Nobody at the keyboard for this long.
const AWAY_SECS: u64 = 300;

/// The one backup or restore that is running.
struct Job {
    running: AtomicBool,
    stop: AtomicBool,
    done: AtomicU64,
    total: AtomicU64,
}
static JOB: Job = Job {
    running: AtomicBool::new(false),
    stop: AtomicBool::new(false),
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
    since: i64,
    last: Option<i64>,
    error: Option<String>,
    tried: i64,
}

fn saved(conn: &rusqlite::Connection) -> rusqlite::Result<Saved> {
    let number = |key| -> rusqlite::Result<Option<i64>> {
        Ok(queries::get_setting(conn, key)?.and_then(|v| v.parse().ok()))
    };
    Ok(Saved {
        dir: queries::get_setting(conn, backup::DIR_KEY)?.filter(|d| !d.is_empty()),
        since: number(backup::SINCE_KEY)?.unwrap_or(0),
        last: number(backup::LAST_KEY)?,
        error: queries::get_setting(conn, backup::ERROR_KEY)?.filter(|e| !e.is_empty()),
        tried: number(backup::TRIED_KEY)?.unwrap_or(0),
    })
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupStatus {
    /// The folder the user picked; `null` while there is no backup.
    dir: Option<String>,
    /// Unix seconds of the last backup.
    last: Option<i64>,
    /// Why the last try failed, as the code of the error.
    error: Option<String>,
    /// It has failed for so long that the user is to know.
    overdue: bool,
    /// The folder is on the disk the mail is on.
    same_disk: bool,
    running: bool,
    /// 0 to 100.
    percent: u64,
}

#[tauri::command]
pub async fn backup_status(state: State<'_, AppState>) -> Result<BackupStatus> {
    let s = state.db.read("backup_status", |conn| saved(conn)).await?;
    let now = chrono::Utc::now().timestamp();
    let (data, dir) = (state.data_dir.clone(), s.dir.clone());
    let same_disk = match dir {
        Some(dir) => {
            tokio::task::spawn_blocking(move || on_the_same_disk(&data, Path::new(&dir))).await?
        }
        None => false,
    };
    Ok(BackupStatus {
        overdue: s.error.is_some() && now - s.last.unwrap_or(0).max(s.since) > TELL_AFTER,
        dir: s.dir,
        last: s.last,
        error: s.error,
        same_disk,
        running: JOB.running.load(Ordering::SeqCst),
        percent: (JOB.done.load(Ordering::Relaxed) * 100)
            .checked_div(JOB.total.load(Ordering::Relaxed))
            .unwrap_or(0),
    })
}

/// A folder OneDrive keeps is on this disk and elsewhere.
fn on_the_same_disk(data_dir: &Path, dir: &Path) -> bool {
    let synced = ["OneDrive", "OneDriveCommercial", "OneDriveConsumer"]
        .iter()
        .filter_map(std::env::var_os)
        .any(|root| !root.is_empty() && dir.starts_with(root));
    !synced && backup::same_disk(data_dir, dir) == Some(true)
}

async fn pick(app: &AppHandle) -> Result<Option<PathBuf>> {
    use tauri_plugin_dialog::DialogExt;
    let dialog = app.dialog().file();
    let picked = tokio::task::spawn_blocking(move || dialog.blocking_pick_folder()).await?;
    picked
        .map(|p| {
            p.into_path()
                .map_err(|e| SkimError::other("io", e.to_string()))
        })
        .transpose()
}

/// Let the user pick the folder, and make the first backup. `false` when they
/// did not pick one.
#[tauri::command]
pub async fn choose_backup_folder(app: AppHandle, state: State<'_, AppState>) -> Result<bool> {
    let Some(mut dir) = pick(&app).await? else {
        return Ok(false);
    };
    // The folder of an earlier backup itself: the one it is in was meant.
    let own = backup::folder_in(Path::new("x"));
    if dir.file_name() == own.file_name() {
        dir.pop();
    }
    if dir.starts_with(&state.data_dir) {
        return Err(SkimError::other(
            "backup_inside",
            "the folder is where the mail itself is",
        ));
    }
    let dir = dir.to_string_lossy().into_owned();
    state
        .db
        .call(move |conn| {
            let tx = conn.transaction()?;
            queries::set_setting(&tx, backup::DIR_KEY, &dir)?;
            let now = chrono::Utc::now().timestamp().to_string();
            queries::set_setting(&tx, backup::SINCE_KEY, &now)?;
            for key in [backup::LAST_KEY, backup::ERROR_KEY, backup::TRIED_KEY] {
                tx.execute("DELETE FROM settings WHERE key = ?1", [key])?;
            }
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
    JOB.stop.store(true, Ordering::SeqCst);
    state
        .db
        .call(|conn| {
            conn.execute(
                "DELETE FROM settings WHERE key IN (?1, ?2, ?3, ?4, ?5)",
                [
                    backup::DIR_KEY,
                    backup::SINCE_KEY,
                    backup::LAST_KEY,
                    backup::ERROR_KEY,
                    backup::TRIED_KEY,
                ],
            )
        })
        .await?;
    let _ = app.emit("backup:updated", json!({}));
    Ok(())
}

#[tauri::command]
pub async fn backup_now(app: AppHandle) -> Result<()> {
    back_up(&app, false).await
}

/// Stop the backup or the restore that is running.
#[tauri::command]
pub fn stop_backup() {
    JOB.stop.store(true, Ordering::SeqCst);
}

/// Back up into the folder the user picked, and note how it went. Quietly:
/// behind everything else the computer does.
async fn back_up(app: &AppHandle, quietly: bool) -> Result<()> {
    let Some(running) = Running::start(app) else {
        return Ok(());
    };
    let state = app.state::<AppState>();
    let Some(dir) = state.db.read("backup_dir", |conn| saved(conn)).await?.dir else {
        return Ok(());
    };
    let (data_dir, picked) = (state.data_dir.clone(), PathBuf::from(&dir));
    let (result, _running) = tokio::task::spawn_blocking(move || {
        let _behind = quietly.then(Behind::start);
        (backup::run(&data_dir, &picked, &running), running)
    })
    .await?;
    note(&state.db, dir, &result).await?;
    result.map(|_| ())
}

async fn note(db: &Db, dir: String, result: &Result<i64>) -> Result<()> {
    let (last, error) = match result {
        Ok(at) => (Some(*at), None),
        // Nothing went wrong.
        Err(e) if e.code() == "backup_stopped" => return Ok(()),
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
        queries::set_setting(conn, backup::TRIED_KEY, &now)?;
        if let Some(at) = last {
            queries::set_setting(conn, backup::LAST_KEY, &at.to_string())?;
        }
        queries::set_setting(conn, backup::ERROR_KEY, error.unwrap_or(""))
    })
    .await
}

/// Whether a backup is to begin now.
fn is_due(s: &Saved, now: i64, away: bool) -> bool {
    let waited = now - s.last.unwrap_or(0);
    s.dir.is_some()
        && waited >= EVERY
        && (s.error.is_none() || now - s.tried >= AGAIN)
        && (away || waited >= OVERDUE)
}

/// Once a day, at a moment nobody is at the computer if there is one.
pub async fn daily(app: AppHandle) {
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

/// Let the user pick where backups are, and list those found. `null` when
/// they did not pick.
#[tauri::command]
pub async fn find_backups(app: AppHandle) -> Result<Option<Vec<Found>>> {
    let Some(dir) = pick(&app).await? else {
        return Ok(None);
    };
    tokio::task::spawn_blocking(move || backup::find(&dir))
        .await?
        .map(Some)
}

/// Put a backup together and start again with it. Returns only if that failed.
#[tauri::command]
pub async fn restore_backup(
    app: AppHandle,
    state: State<'_, AppState>,
    path: String,
    at: i64,
) -> Result<()> {
    struct Restoring;
    impl Drop for Restoring {
        fn drop(&mut self) {
            RESTORING.store(false, Ordering::Relaxed);
        }
    }
    let Some(running) = Running::start(&app) else {
        return Err(SkimError::other("backup_busy", "a backup is running"));
    };
    RESTORING.store(true, Ordering::Relaxed);
    let _restoring = Restoring;
    let data_dir = state.data_dir.clone();
    let (result, _running) = tokio::task::spawn_blocking(move || {
        let result = backup::stage(Path::new(&path), at, &data_dir, &running);
        (result, running)
    })
    .await?;
    let missing = result.inspect_err(|e| {
        crate::append_log("skim-backup.log", &format!("restore: {}: {e}", e.code()));
    })?;
    if missing > 0 {
        crate::append_log(
            "skim-backup.log",
            &format!("restored without {missing} files that are not in the backup"),
        );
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
    app.restart()
}

/// The moment the mailbox was brought back to, once after a restore.
#[tauri::command]
pub async fn restored_from(state: State<'_, AppState>, seen: bool) -> Result<Option<i64>> {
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
            Ok(at.and_then(|v| v.parse().ok()))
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
    }
}
