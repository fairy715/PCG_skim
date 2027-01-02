use crate::db::Db;
use crate::mail::sync::SyncHandle;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::Mutex;

pub type AiLinks = Arc<std::sync::Mutex<HashMap<String, tokio::sync::oneshot::Sender<bool>>>>;

#[derive(Default)]
pub struct AiTasks {
    running: HashMap<String, tokio::task::AbortHandle>,
    /// Stopped before they ran: the letters are fetched first, which takes
    /// seconds, and "stop" in that time must still mean nothing is sent.
    stopped: VecDeque<String>,
}

impl AiTasks {
    /// Run `work`, unless the user has already stopped it.
    pub fn start(
        &mut self,
        request_id: String,
        work: impl std::future::Future<Output = ()> + Send + 'static,
    ) {
        if let Some(at) = self.stopped.iter().position(|id| *id == request_id) {
            self.stopped.remove(at);
            return;
        }
        self.running.retain(|_, h| !h.is_finished());
        self.running
            .insert(request_id, tokio::spawn(work).abort_handle());
    }

    pub fn stop(&mut self, request_id: String) {
        if let Some(handle) = self.running.remove(&request_id) {
            handle.abort();
            return;
        }
        // Not known: still fetching, or already done. A few are remembered.
        self.stopped.push_back(request_id);
        if self.stopped.len() > 32 {
            self.stopped.pop_front();
        }
    }
}

pub struct AppState {
    pub db: Db,
    pub data_dir: PathBuf,
    pub engines: Mutex<HashMap<String, SyncHandle>>,
    /// In-flight AI requests, cancellable by request id.
    pub ai_tasks: std::sync::Mutex<AiTasks>,
    /// By request id: a link its answer wants opened, waiting for the user.
    pub ai_links: AiLinks,
    /// Thread to open once the frontend is ready, set when the app is
    /// cold-launched by a `skim://open` toast click.
    /// `(folder_id, thread_id, message_id)`.
    pub pending_open: std::sync::Mutex<Option<(i64, i64, i64)>>,
    /// The last mail that was filed, until it can no longer be taken back.
    pub last_filing: std::sync::Mutex<Option<crate::commands::mail::Filing>>,
}

impl AppState {
    pub fn new(db: Db, data_dir: PathBuf) -> Self {
        Self {
            db,
            data_dir,
            engines: Mutex::new(HashMap::new()),
            ai_tasks: std::sync::Mutex::default(),
            ai_links: Arc::default(),
            pending_open: std::sync::Mutex::new(None),
            last_filing: std::sync::Mutex::new(None),
        }
    }
}
