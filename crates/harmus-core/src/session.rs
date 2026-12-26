//! Sessions: live message history, plans, change tracking, verification
//! state, and JSONL persistence under `.harmus/sessions/`.
//!
//! Transcript records:
//! - `session` — header (id, model, cwd, name, version)
//! - `message` — one message with content blocks
//! - `usage` — token usage for one model response
//! - `plan` — the current plan
//! - `compact` — a compaction (summary plus the absolute message range removed)
//! - `meta` — a rename
//! - `summary` — a persistent task summary

use crate::context::ContextFile;
use crate::plan::Plan;
use crate::types::{Message, Usage};
use crate::util::short_id;
use crate::verify::VerificationReport;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// One file modified during the session.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileChange {
    pub path: String,
    /// `created`, `modified`, `updated`, or `deleted`.
    pub action: String,
    pub tool: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_bytes: Option<u64>,
    pub at: String,
    /// Task workspace this change belongs to, when one is active.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
}

/// A task workspace: a named unit of work that groups changes.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskRecord {
    pub id: String,
    pub title: String,
    /// `active`, `completed`, `failed`, or `abandoned`.
    pub status: String,
    pub started_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<String>,
    #[serde(default)]
    pub files: Vec<String>,
}

/// A live session.
pub struct Session {
    pub id: String,
    pub cwd: PathBuf,
    pub root: PathBuf,
    model_id: Mutex<String>,
    messages: Mutex<Vec<Message>>,
    pub context_files: Vec<ContextFile>,
    pub system_prompt: String,
    file: Mutex<Option<std::fs::File>>,
    pub cancel: Arc<AtomicBool>,
    /// Cumulative usage across the session.
    pub usage: Mutex<Usage>,
    /// Path of the JSONL transcript.
    pub path: PathBuf,
    /// Optional human-readable session name.
    pub name: Mutex<Option<String>>,
    /// Current plan, when the session is in planning/execution mode.
    pub plan: Mutex<Option<Plan>>,
    /// Files modified through tools.
    pub changes: Mutex<Vec<FileChange>>,
    /// Last verification report.
    pub verification: Mutex<Option<VerificationReport>>,
    /// Context window of the session model (tokens).
    context_window: AtomicU64,
    /// Number of messages ever persisted.
    transcript_count: AtomicUsize,
    /// Absolute transcript index of the first in-memory message.
    history_start: AtomicUsize,
    /// Persistent task summary carried across compactions/resumes.
    pub task_summary: Mutex<Option<String>>,
    /// Files read during this session (absolute path keys).
    read_files: Mutex<HashSet<String>>,
    /// Content hash the session last observed for a file (from a read or a
    /// write it performed). Used to refuse overwriting concurrent user edits.
    known_hashes: Mutex<HashMap<String, String>>,
    /// Number of recorded changes at the last verification. Comparing counts
    /// is immune to the one-second resolution of transcript timestamps.
    verified_change_count: Mutex<Option<usize>>,
    /// Files with uncommitted git changes when the session started.
    pre_dirty: Mutex<HashSet<String>>,
    /// Task workspaces recorded in this session.
    pub tasks: Mutex<Vec<TaskRecord>>,
    /// The active task id, when one is open.
    current_task: Mutex<Option<String>>,
    /// Last checkpoint write error, surfaced in reports instead of hidden.
    checkpoint_error: Mutex<Option<String>>,
    /// Whether file snapshots are recorded (from `checkpoints` config).
    checkpoints: AtomicBool,
    /// Interrupted task steps recovered when the session was resumed.
    recovered_tasks: AtomicUsize,
    /// Orchestration pause flag (the TUI sets and clears it).
    paused: AtomicBool,
    /// Total time spent paused, in milliseconds.
    paused_ms: std::sync::atomic::AtomicU64,
    /// Per-task cancellation flags, keyed by task id.
    task_cancels: Mutex<HashMap<String, Arc<AtomicBool>>>,
    /// Last orchestration state persisted for this session.
    orchestration: Mutex<Option<OrchestrationState>>,
    pub created_at: String,
}

/// Durable orchestration state, written at the end of a run so a restart can
/// tell completed work from interrupted work, pending integration, and
/// unresolved conflicts.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrchestrationState {
    /// `finished`, `incomplete`, or `cancelled`.
    pub phase: String,
    #[serde(default)]
    pub tasks_completed: Vec<String>,
    #[serde(default)]
    pub pending_integration: Vec<String>,
    #[serde(default)]
    pub conflicts: Vec<String>,
    pub updated_at: String,
}

impl Session {
    /// Create a session, writing the header line to the JSONL transcript.
    pub fn new(
        cwd: PathBuf,
        root: PathBuf,
        model_id: String,
        context_files: Vec<ContextFile>,
        system_prompt: String,
    ) -> Session {
        let id = format!("{}-{}", crate::util::timestamp_compact(), short_id());
        let dir = root.join(".harmus").join("sessions");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(format!("{id}.jsonl"));
        let created_at = crate::util::timestamp_iso();

        let header = serde_json::json!({
            "type": "session",
            "id": id,
            "createdAt": created_at,
            "cwd": cwd.to_string_lossy(),
            "model": model_id,
            "name": Value::Null,
            "version": crate::VERSION,
            "product": format!("{} v{}", crate::PRODUCT, crate::VERSION),
        });
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            let _ = writeln!(f, "{header}");
        }

        Session {
            id,
            cwd,
            root,
            model_id: Mutex::new(model_id),
            messages: Mutex::new(Vec::new()),
            context_files,
            system_prompt,
            file: Mutex::new(None),
            cancel: Arc::new(AtomicBool::new(false)),
            usage: Mutex::new(Usage::default()),
            path,
            name: Mutex::new(None),
            plan: Mutex::new(None),
            changes: Mutex::new(Vec::new()),
            verification: Mutex::new(None),
            context_window: AtomicU64::new(crate::config::DEFAULT_CONTEXT_WINDOW),
            transcript_count: AtomicUsize::new(0),
            history_start: AtomicUsize::new(0),
            task_summary: Mutex::new(None),
            read_files: Mutex::new(HashSet::new()),
            known_hashes: Mutex::new(HashMap::new()),
            verified_change_count: Mutex::new(None),
            pre_dirty: Mutex::new(HashSet::new()),
            tasks: Mutex::new(Vec::new()),
            current_task: Mutex::new(None),
            checkpoint_error: Mutex::new(None),
            checkpoints: AtomicBool::new(true),
            recovered_tasks: AtomicUsize::new(0),
            paused: AtomicBool::new(false),
            paused_ms: std::sync::atomic::AtomicU64::new(0),
            task_cancels: Mutex::new(HashMap::new()),
            orchestration: Mutex::new(None),
            created_at,
        }
    }

    /// Resume a saved session from its transcript.
    pub fn resume(
        path: &Path,
        cwd: PathBuf,
        root: PathBuf,
        context_files: Vec<ContextFile>,
        system_prompt: String,
        model_override: Option<String>,
    ) -> Result<Session, String> {
        let transcript = load_transcript(path)?;
        let id = transcript.id.clone().unwrap_or_else(|| {
            path.file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default()
        });
        let model = model_override
            .or(transcript.model.clone())
            .ok_or_else(|| "session has no model recorded; pass --model".to_string())?;
        let session = Session {
            id,
            cwd,
            root,
            model_id: Mutex::new(model),
            messages: Mutex::new(transcript.messages.clone()),
            context_files,
            system_prompt,
            file: Mutex::new(None),
            cancel: Arc::new(AtomicBool::new(false)),
            usage: Mutex::new(transcript.usage),
            path: path.to_path_buf(),
            name: Mutex::new(transcript.name.clone()),
            plan: Mutex::new(transcript.plan.clone()),
            changes: Mutex::new(transcript.changes.clone()),
            verification: Mutex::new(transcript.verification.clone()),
            context_window: AtomicU64::new(crate::config::DEFAULT_CONTEXT_WINDOW),
            transcript_count: AtomicUsize::new(transcript.message_count),
            history_start: AtomicUsize::new(0),
            task_summary: Mutex::new(transcript.task_summary.clone()),
            read_files: Mutex::new(HashSet::new()),
            known_hashes: Mutex::new(HashMap::new()),
            verified_change_count: Mutex::new(transcript.verified_change_count),
            pre_dirty: Mutex::new(HashSet::new()),
            tasks: Mutex::new(transcript.tasks.clone()),
            current_task: Mutex::new(
                transcript
                    .tasks
                    .iter()
                    .rev()
                    .find(|t| t.status == "active")
                    .map(|t| t.id.clone()),
            ),
            checkpoint_error: Mutex::new(None),
            checkpoints: AtomicBool::new(true),
            recovered_tasks: AtomicUsize::new(0),
            paused: AtomicBool::new(false),
            paused_ms: std::sync::atomic::AtomicU64::new(0),
            task_cancels: Mutex::new(HashMap::new()),
            orchestration: Mutex::new(None),
            created_at: transcript.created_at.clone(),
        };
        let recovered = session.recover_interrupted_plan();
        session.append_record(&serde_json::json!({
            "type": "resumed",
            "at": crate::util::timestamp_iso(),
            "version": crate::VERSION,
            "recoveredTasks": recovered,
        }));
        Ok(session)
    }

    /// Push a message into the history (and persist it).
    pub fn push_message(&self, m: Message) {
        self.persist_message(&m);
        self.messages.lock().unwrap().push(m);
    }

    /// Append to history without persisting (used by resume and compaction).
    pub fn restore_message(&self, m: Message) {
        self.messages.lock().unwrap().push(m);
    }

    /// A snapshot of the in-memory history.
    pub fn messages(&self) -> Vec<Message> {
        self.messages.lock().unwrap().clone()
    }

    /// Replace the in-memory history after a compaction.
    pub fn replace_history(&self, messages: Vec<Message>) {
        *self.messages.lock().unwrap() = messages;
    }

    pub fn message_count(&self) -> usize {
        self.messages.lock().unwrap().len()
    }

    pub fn model_id(&self) -> String {
        self.model_id.lock().unwrap().clone()
    }

    pub fn set_model_id(&self, id: &str) {
        *self.model_id.lock().unwrap() = id.to_string();
    }

    pub fn name(&self) -> Option<String> {
        self.name.lock().unwrap().clone()
    }

    pub fn set_name(&self, name: &str) {
        let name = name.trim();
        *self.name.lock().unwrap() = (!name.is_empty()).then(|| name.to_string());
        self.append_record(&serde_json::json!({
            "type": "meta",
            "name": if name.is_empty() { Value::Null } else { Value::String(name.to_string()) },
            "at": crate::util::timestamp_iso(),
        }));
    }

    pub fn plan(&self) -> Option<Plan> {
        self.plan.lock().unwrap().clone()
    }

    pub fn set_plan(&self, plan: Plan) {
        self.append_record(&serde_json::json!({
            "type": "plan",
            "plan": plan.to_json(),
            "at": crate::util::timestamp_iso(),
        }));
        *self.plan.lock().unwrap() = Some(plan);
    }

    /// Number of task steps recovered from an interrupted run.
    pub fn recovered_tasks(&self) -> usize {
        self.recovered_tasks.load(Ordering::Relaxed)
    }

    /// Mark steps that were running when the process stopped as pending, so
    /// they can be retried, and record how many were recovered. A step that
    /// was waiting for approval is also returned to pending: the approval it
    /// needed is no longer valid after a restart.
    pub fn recover_interrupted_plan(&self) -> usize {
        let recovered = {
            let mut guard = self.plan.lock().unwrap();
            match guard.as_mut() {
                Some(plan) => plan.recover_after_restart(),
                None => 0,
            }
        };
        if recovered > 0 {
            self.recovered_tasks.store(recovered, Ordering::Relaxed);
            let snapshot = self.plan.lock().unwrap().clone();
            if let Some(plan) = snapshot {
                self.append_record(&serde_json::json!({
                    "type": "plan",
                    "plan": plan.to_json(),
                    "at": crate::util::timestamp_iso(),
                }));
            }
        }
        recovered
    }

    /// Pause scheduling. Running agents finish their current turn; the
    /// orchestrator starts nothing new until `resume`.
    pub fn pause(&self) {
        self.paused.store(true, Ordering::Relaxed);
        self.append_record(&serde_json::json!({
            "type": "orchestration_pause",
            "at": crate::util::timestamp_iso(),
        }));
    }

    pub fn unpause(&self) {
        self.paused.store(false, Ordering::Relaxed);
        self.append_record(&serde_json::json!({
            "type": "orchestration_resume",
            "at": crate::util::timestamp_iso(),
        }));
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    /// Add to the paused-time counter (used by the orchestrator).
    pub fn add_paused_ms(&self, ms: u64) {
        self.paused_ms
            .fetch_add(ms, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn paused_ms(&self) -> u64 {
        self.paused_ms.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The cancellation flag for one task, created on demand. The orchestrator
    /// passes it to the subagent watchdog, so cancelling one task does not
    /// cancel the run.
    pub fn task_cancel_flag(&self, task_id: &str) -> Arc<AtomicBool> {
        let mut guards = self.task_cancels.lock().unwrap();
        Arc::clone(
            guards
                .entry(task_id.to_string())
                .or_insert_with(|| Arc::new(AtomicBool::new(false))),
        )
    }

    /// Cancel one task. Returns false when the task id is unknown.
    pub fn cancel_task(&self, task_id: &str) -> bool {
        let guards = self.task_cancels.lock().unwrap();
        match guards.get(task_id) {
            Some(flag) => {
                flag.store(true, Ordering::Relaxed);
                true
            }
            None => false,
        }
    }

    pub fn is_task_cancelled(&self, task_id: &str) -> bool {
        self.task_cancels
            .lock()
            .unwrap()
            .get(task_id)
            .map(|flag| flag.load(Ordering::Relaxed))
            .unwrap_or(false)
    }

    /// Forget per-task flags. Called when a run starts, so a previous
    /// cancellation does not leak into the next one.
    pub fn clear_task_cancels(&self) {
        self.task_cancels.lock().unwrap().clear();
    }

    /// Persist the latest orchestration state. Recovery reads this to tell
    /// finished work from interrupted work.
    pub fn set_orchestration_state(&self, state: OrchestrationState) {
        self.append_record(&serde_json::json!({
            "type": "orchestration",
            "state": state,
            "at": crate::util::timestamp_iso(),
        }));
        *self.orchestration.lock().unwrap() = Some(state);
    }

    pub fn orchestration_state(&self) -> Option<OrchestrationState> {
        self.orchestration.lock().unwrap().clone()
    }

    /// Apply a plan update from the `update_plan` tool.
    pub fn update_plan(&self, input: &Value) -> Result<Plan, String> {
        let mut guard = self.plan.lock().unwrap();
        let mut plan = guard
            .clone()
            .unwrap_or_else(|| Plan::new("task", Vec::new()));
        plan.update_from_input(input)?;
        self.append_record(&serde_json::json!({
            "type": "plan",
            "plan": plan.to_json(),
            "at": crate::util::timestamp_iso(),
        }));
        *guard = Some(plan.clone());
        Ok(plan)
    }

    /// Record a persistent task summary.
    pub fn set_task_summary(&self, text: &str) {
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        *self.task_summary.lock().unwrap() = Some(text.to_string());
        self.append_record(&serde_json::json!({
            "type": "summary",
            "text": text,
            "at": crate::util::timestamp_iso(),
        }));
    }

    pub fn task_summary(&self) -> Option<String> {
        self.task_summary.lock().unwrap().clone()
    }

    /// Record a file modification. The original content is copied into the
    /// checkpoint store before the change is written to the transcript.
    pub fn record_change(
        &self,
        path: &Path,
        action: &str,
        tool: &str,
        before: Option<&str>,
        after: Option<&str>,
    ) {
        self.remember_observed(path, after);
        let task_id = self.current_task_id();
        let change = FileChange {
            path: path.to_string_lossy().to_string(),
            action: action.to_string(),
            tool: tool.to_string(),
            before_hash: before.map(crate::util::content_hash),
            after_hash: after.map(crate::util::content_hash),
            before_bytes: before.map(|b| b.len() as u64),
            after_bytes: after.map(|b| b.len() as u64),
            at: crate::util::timestamp_iso(),
            task_id: task_id.clone(),
        };
        if !self.checkpoints.load(Ordering::Relaxed) {
            self.append_record(&serde_json::json!({ "type": "change", "change": change }));
            self.changes.lock().unwrap().push(change);
            self.record_task_file(path);
            return;
        }
        if let Err(e) = crate::checkpoint::record(
            &self.root,
            &self.id,
            path,
            action,
            tool,
            before,
            after,
            task_id.as_deref(),
        ) {
            *self.checkpoint_error.lock().unwrap() = Some(e.clone());
            self.append_record(&serde_json::json!({
                "type": "notice",
                "text": format!("checkpoint unavailable: {e}"),
                "at": crate::util::timestamp_iso(),
            }));
        }
        self.append_record(&serde_json::json!({ "type": "change", "change": change }));
        self.changes.lock().unwrap().push(change);
        self.record_task_file(path);
    }

    fn record_task_file(&self, path: &Path) {
        let Some(task_id) = self.current_task_id() else {
            return;
        };
        let path = path.to_string_lossy().to_string();
        let mut tasks = self.tasks.lock().unwrap();
        if let Some(task) = tasks.iter_mut().find(|t| t.id == task_id) {
            if !task.files.contains(&path) {
                task.files.push(path);
            }
        }
    }

    /// Enable or disable checkpoint snapshots for this session.
    pub fn set_checkpoints(&self, on: bool) {
        self.checkpoints.store(on, Ordering::Relaxed);
    }

    /// Begin a task workspace. Only one task is active at a time; starting a
    /// new one leaves the previous task open unless it is ended explicitly.
    pub fn begin_task(&self, title: &str) -> TaskRecord {
        let title = title.trim();
        let title = if title.is_empty() {
            "untitled task"
        } else {
            title
        };
        let task = TaskRecord {
            id: format!("{}-{}", crate::util::timestamp_compact(), short_id()),
            title: title.to_string(),
            status: "active".into(),
            started_at: crate::util::timestamp_iso(),
            ended_at: None,
            files: Vec::new(),
        };
        self.append_record(&serde_json::json!({
            "type": "task",
            "task": task,
            "at": crate::util::timestamp_iso(),
        }));
        *self.current_task.lock().unwrap() = Some(task.id.clone());
        self.tasks.lock().unwrap().push(task.clone());
        task
    }

    /// End the active task workspace.
    pub fn end_task(&self, status: &str) -> Option<TaskRecord> {
        let status = match status {
            "completed" | "failed" | "abandoned" => status,
            _ => "completed",
        };
        let current = self.current_task.lock().unwrap().clone();
        let id = current?;
        let mut tasks = self.tasks.lock().unwrap();
        let task = tasks.iter_mut().find(|t| t.id == id)?;
        task.status = status.to_string();
        task.ended_at = Some(crate::util::timestamp_iso());
        let updated = task.clone();
        drop(tasks);
        self.append_record(&serde_json::json!({
            "type": "task",
            "task": updated,
            "at": crate::util::timestamp_iso(),
        }));
        *self.current_task.lock().unwrap() = None;
        Some(updated)
    }

    pub fn task_list(&self) -> Vec<TaskRecord> {
        self.tasks.lock().unwrap().clone()
    }

    pub fn current_task_id(&self) -> Option<String> {
        self.current_task.lock().unwrap().clone()
    }

    pub fn current_task(&self) -> Option<TaskRecord> {
        let id = self.current_task_id()?;
        self.tasks
            .lock()
            .unwrap()
            .iter()
            .find(|t| t.id == id)
            .cloned()
    }

    /// The last checkpoint failure, if any. Reported instead of hidden.
    pub fn checkpoint_error(&self) -> Option<String> {
        self.checkpoint_error.lock().unwrap().clone()
    }

    pub fn changes(&self) -> Vec<FileChange> {
        self.changes.lock().unwrap().clone()
    }

    /// Mark a file as read in this session and remember the content the
    /// session actually saw, so a later write can detect concurrent edits.
    pub fn mark_read(&self, path: &Path) {
        self.read_files.lock().unwrap().insert(path_key(path));
        if let Ok(bytes) = std::fs::read(path) {
            if let Ok(text) = String::from_utf8(bytes) {
                self.remember_observed(path, Some(&text));
            }
        }
    }

    /// Remember the content hash the session last observed for a path.
    fn remember_observed(&self, path: &Path, content: Option<&str>) {
        let key = path_key(path);
        let mut hashes = self.known_hashes.lock().unwrap();
        match content {
            Some(text) => {
                hashes.insert(key, crate::util::content_hash(text));
            }
            None => {
                hashes.remove(&key);
            }
        }
    }

    /// Whether the file changed on disk since the session last read or wrote
    /// it. `None` when the session has no observation of the file.
    pub fn stale_since_read(&self, path: &Path) -> Option<String> {
        let key = path_key(path);
        let known = self.known_hashes.lock().unwrap().get(&key).cloned()?;
        match std::fs::read(path) {
            Ok(bytes) => {
                let current = crate::util::content_hash(&String::from_utf8_lossy(&bytes));
                (current != known)
                    .then(|| "the file changed on disk since you last read or wrote it".to_string())
            }
            Err(_) => {
                Some("the file was removed from disk since you last read or wrote it".to_string())
            }
        }
    }

    pub fn was_read(&self, path: &Path) -> bool {
        self.read_files.lock().unwrap().contains(&path_key(path))
    }

    /// Whether this session already changed a file.
    pub fn was_changed(&self, path: &Path) -> bool {
        let key = path_key(path);
        self.changes
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.path == key || c.path == path.to_string_lossy())
    }

    /// Record the files that were already dirty when the session started.
    pub fn set_pre_dirty(&self, paths: Vec<PathBuf>) {
        let mut guard = self.pre_dirty.lock().unwrap();
        for path in paths {
            guard.insert(path_key(&path));
        }
    }

    pub fn is_pre_dirty(&self, path: &Path) -> bool {
        self.pre_dirty.lock().unwrap().contains(&path_key(path))
    }

    pub fn record_verification(&self, report: &VerificationReport) {
        let change_count = self.changes.lock().unwrap().len();
        self.append_record(&serde_json::json!({
            "type": "verification",
            "ok": report.ok,
            "skipped": report.skipped,
            "commands": report.commands,
            "changeCount": change_count,
            "at": report.at,
        }));
        *self.verification.lock().unwrap() = Some(report.clone());
        *self.verified_change_count.lock().unwrap() = Some(change_count);
    }

    /// Whether the last verification covers every change recorded so far.
    pub fn verification_is_current(&self) -> bool {
        let verified = *self.verified_change_count.lock().unwrap();
        match verified {
            Some(count) => count == self.changes.lock().unwrap().len(),
            None => false,
        }
    }

    pub fn verification(&self) -> Option<VerificationReport> {
        self.verification.lock().unwrap().clone()
    }

    /// Append one record to the transcript.
    pub fn append_record(&self, record: &Value) {
        let mut guard = self.file.lock().unwrap();
        if guard.is_none() {
            *guard = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)
                .ok();
        }
        if let Some(f) = guard.as_mut() {
            let _ = writeln!(f, "{record}");
        }
    }

    pub fn persist_message(&self, m: &Message) {
        let record = serde_json::json!({
            "type": "message",
            "role": m.role.to_string(),
            "content": m.content,
        });
        self.append_record(&record);
        self.transcript_count.fetch_add(1, Ordering::Relaxed);
    }

    pub fn add_usage(&self, u: Usage) {
        self.usage.lock().unwrap().add(u);
        self.append_record(&serde_json::json!({
            "type": "usage",
            "input": u.input_tokens,
            "output": u.output_tokens,
        }));
    }

    pub fn usage_snapshot(&self) -> Usage {
        *self.usage.lock().unwrap()
    }

    pub fn context_window(&self) -> u64 {
        self.context_window.load(Ordering::Relaxed)
    }

    pub fn set_context_window(&self, window: u64) {
        if window > 0 {
            self.context_window.store(window, Ordering::Relaxed);
        }
    }

    /// Record a compaction and update the absolute history window.
    pub fn record_compaction(
        &self,
        summary: &str,
        removed: usize,
        kept: usize,
        before: u64,
        after: u64,
    ) {
        let start = self.history_start.load(Ordering::Relaxed);
        let end = start + removed;
        self.history_start.store(start + removed, Ordering::Relaxed);
        self.append_record(&serde_json::json!({
            "type": "compact",
            "summary": summary,
            "from": start,
            "to": end,
            "removed": removed,
            "kept": kept,
            "beforeTokens": before,
            "afterTokens": after,
            "at": crate::util::timestamp_iso(),
        }));
    }
}

fn path_key(path: &Path) -> String {
    crate::util::absolute(path).to_string_lossy().to_string()
}

/// A summarized session on disk.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSummary {
    pub id: String,
    pub path: PathBuf,
    pub model: String,
    pub created_at: String,
    pub updated_at: String,
    pub cwd: String,
    pub name: Option<String>,
    pub message_count: usize,
    /// First user message text, as a preview.
    pub preview: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Rendered plan progress, when the session has a plan.
    pub plan: Option<String>,
}

/// Parsed transcript data.
#[derive(Debug, Clone, Default)]
pub struct Transcript {
    pub id: Option<String>,
    pub model: Option<String>,
    pub name: Option<String>,
    pub created_at: String,
    pub cwd: Option<String>,
    /// Full message list with compaction summaries applied.
    pub messages: Vec<Message>,
    pub message_count: usize,
    pub usage: Usage,
    pub plan: Option<Plan>,
    pub task_summary: Option<String>,
    pub tasks: Vec<TaskRecord>,
    pub changes: Vec<FileChange>,
    pub verification: Option<VerificationReport>,
    /// Number of changes the recorded verification covered, when known.
    pub verified_change_count: Option<usize>,
}

/// A compaction record.
#[derive(Debug, Clone)]
struct Compaction {
    summary: String,
    from: usize,
    to: usize,
}

/// Load a transcript, applying compaction records.
pub fn load_transcript(path: &Path) -> Result<Transcript, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("cannot read session: {e}"))?;
    let mut transcript = Transcript::default();
    let mut full: Vec<Message> = Vec::new();
    let mut compactions: Vec<Compaction> = Vec::new();

    for line in text.lines() {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        match value.get("type").and_then(Value::as_str) {
            Some("session") => {
                transcript.id = value.get("id").and_then(Value::as_str).map(str::to_string);
                transcript.model = value
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                transcript.name = value
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                transcript.created_at = value
                    .get("createdAt")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                transcript.cwd = value.get("cwd").and_then(Value::as_str).map(str::to_string);
            }
            Some("message") => {
                if let Some(message) = message_from_record(&value) {
                    full.push(message);
                }
            }
            Some("usage") => {
                transcript.usage.add(Usage {
                    input_tokens: value.get("input").and_then(Value::as_u64).unwrap_or(0),
                    output_tokens: value.get("output").and_then(Value::as_u64).unwrap_or(0),
                });
            }
            Some("plan") => {
                if let Some(plan) = value.get("plan").and_then(Plan::from_json) {
                    transcript.plan = Some(plan);
                }
            }
            Some("meta") => {
                transcript.name = value
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::to_string);
            }
            Some("summary") => {
                transcript.task_summary = value
                    .get("text")
                    .and_then(Value::as_str)
                    .map(str::to_string);
            }
            Some("change") => {
                if let Some(change) = value
                    .get("change")
                    .and_then(|v| serde_json::from_value::<FileChange>(v.clone()).ok())
                {
                    transcript.changes.push(change);
                }
            }
            Some("verification") => {
                let ok = value.get("ok").and_then(Value::as_bool).unwrap_or(true);
                let skipped = value
                    .get("skipped")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let at = value
                    .get("at")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let commands = value
                    .get("commands")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default();
                transcript.verification = Some(VerificationReport {
                    ok,
                    skipped,
                    commands,
                    at,
                });
                transcript.verified_change_count = value
                    .get("changeCount")
                    .and_then(Value::as_u64)
                    .map(|count| count as usize);
            }
            Some("task") => {
                if let Some(task) = value
                    .get("task")
                    .and_then(|v| serde_json::from_value::<TaskRecord>(v.clone()).ok())
                {
                    if let Some(existing) = transcript.tasks.iter_mut().find(|t| t.id == task.id) {
                        *existing = task;
                    } else {
                        transcript.tasks.push(task);
                    }
                }
            }
            Some("compact") => {
                if let (Some(summary), Some(from), Some(to)) = (
                    value.get("summary").and_then(Value::as_str),
                    value.get("from").and_then(Value::as_u64),
                    value.get("to").and_then(Value::as_u64),
                ) {
                    compactions.push(Compaction {
                        summary: summary.to_string(),
                        from: from as usize,
                        to: to as usize,
                    });
                }
            }
            _ => {}
        }
    }

    transcript.message_count = full.len();
    let mut history = full;
    // Apply compactions in transcript order using their absolute ranges.
    let mut shift: usize = 0;
    for compaction in compactions {
        let from = compaction.from.saturating_sub(shift).min(history.len());
        let to = compaction.to.saturating_sub(shift).min(history.len());
        if from >= to {
            continue;
        }
        history.drain(from..to);
        history.insert(
            from,
            Message::user_text(format!(
                "[Compacted conversation summary — earlier turns, retained for context]\n{}",
                compaction.summary
            )),
        );
        shift += (compaction.to - compaction.from).saturating_sub(1);
    }
    transcript.messages = history;
    Ok(transcript)
}

fn message_from_record(value: &Value) -> Option<Message> {
    let role = match value.get("role").and_then(Value::as_str)? {
        "user" => crate::types::Role::User,
        "assistant" => crate::types::Role::Assistant,
        _ => return None,
    };
    let content: Vec<crate::types::ContentBlock> = value
        .get("content")
        .cloned()
        .unwrap_or_default()
        .as_array()
        .map(|values| {
            values
                .iter()
                .filter_map(|c| serde_json::from_value(c.clone()).ok())
                .collect()
        })
        .unwrap_or_default();
    Some(Message { role, content })
}

/// List saved sessions under a project root, newest first.
pub fn list_sessions(root: &Path) -> Vec<SessionSummary> {
    let dir = root.join(".harmus").join("sessions");
    let mut out = Vec::new();
    let entries = match std::fs::read_dir(&dir) {
        Ok(e) => e,
        Err(_) => return out,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        if let Some(sum) = summarize(&path) {
            out.push(sum);
        }
    }
    out.sort_by(|a, b| {
        b.created_at
            .cmp(&a.created_at)
            .then_with(|| b.updated_at.cmp(&a.updated_at))
    });
    out
}

fn summarize(path: &Path) -> Option<SessionSummary> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut summary = SessionSummary {
        id: path.file_stem()?.to_string_lossy().to_string(),
        path: path.to_path_buf(),
        model: String::new(),
        created_at: String::new(),
        updated_at: String::new(),
        cwd: String::new(),
        name: None,
        message_count: 0,
        preview: String::new(),
        input_tokens: 0,
        output_tokens: 0,
        plan: None,
    };
    for line in text.lines() {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        match value.get("type").and_then(Value::as_str) {
            Some("session") => {
                summary.id = value
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or(&summary.id)
                    .to_string();
                summary.model = value
                    .get("model")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                summary.created_at = value
                    .get("createdAt")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                summary.cwd = value
                    .get("cwd")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                summary.name = value
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::to_string);
            }
            Some("meta") => {
                if let Some(at) = value.get("at").and_then(Value::as_str) {
                    summary.updated_at = at.to_string();
                }
                if value.get("name").is_some() {
                    summary.name = value
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                }
            }
            Some("message") => {
                summary.message_count += 1;
                if summary.preview.is_empty()
                    && value.get("role").and_then(Value::as_str) == Some("user")
                {
                    summary.preview = value
                        .pointer("/content/0/text")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .chars()
                        .take(80)
                        .collect();
                }
            }
            Some("usage") => {
                summary.input_tokens += value.get("input").and_then(Value::as_u64).unwrap_or(0);
                summary.output_tokens += value.get("output").and_then(Value::as_u64).unwrap_or(0);
            }
            Some("plan") => {
                if let Some(plan) = value.get("plan").and_then(Plan::from_json) {
                    summary.plan = Some(plan.summary_line());
                }
            }
            _ => {}
        }
    }
    if summary.updated_at.is_empty() {
        summary.updated_at = summary.created_at.clone();
    }
    Some(summary)
}

/// Find a session by full id or unique id prefix.
pub fn find_session(root: &Path, id_or_prefix: &str) -> Option<SessionSummary> {
    list_sessions(root)
        .into_iter()
        .find(|s| s.id == id_or_prefix || s.id.starts_with(id_or_prefix))
}

/// Rename a saved session by appending a meta record.
pub fn rename_session(
    root: &Path,
    id_or_prefix: &str,
    name: &str,
) -> Result<SessionSummary, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("session name must not be empty".into());
    }
    if name.chars().count() > 120 {
        return Err("session name is too long (max 120 characters)".into());
    }
    let session = find_session(root, id_or_prefix)
        .ok_or_else(|| format!("no session matching `{id_or_prefix}`"))?;
    let record = serde_json::json!({
        "type": "meta",
        "name": name,
        "at": crate::util::timestamp_iso(),
    });
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&session.path)
        .map_err(|e| format!("cannot open session: {e}"))?;
    writeln!(file, "{record}").map_err(|e| format!("cannot write session: {e}"))?;
    find_session(root, &session.id).ok_or_else(|| "session vanished".into())
}

/// Delete a saved session. Only files inside `.harmus/sessions/` are removed.
pub fn delete_session(root: &Path, id_or_prefix: &str) -> Result<SessionSummary, String> {
    let session = find_session(root, id_or_prefix)
        .ok_or_else(|| format!("no session matching `{id_or_prefix}`"))?;
    let sessions_dir = crate::util::absolute(&root.join(".harmus").join("sessions"));
    let path = crate::util::absolute(&session.path);
    if !path.starts_with(&sessions_dir)
        || path.extension().and_then(|e| e.to_str()) != Some("jsonl")
    {
        return Err("refusing to delete a file outside .harmus/sessions".into());
    }
    std::fs::remove_file(&path).map_err(|e| format!("cannot delete session: {e}"))?;
    Ok(session)
}

/// A search hit inside a session.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionMatch {
    pub id: String,
    pub path: PathBuf,
    pub role: String,
    pub line: usize,
    pub text: String,
}

/// Search saved session transcripts for a case-insensitive substring.
pub fn search_sessions(root: &Path, query: &str, limit: usize) -> Vec<SessionMatch> {
    let needle = query.trim().to_lowercase();
    let mut out = Vec::new();
    if needle.is_empty() {
        return out;
    }
    for summary in list_sessions(root) {
        if summary
            .name
            .as_deref()
            .is_some_and(|name| name.to_lowercase().contains(&needle))
        {
            out.push(SessionMatch {
                id: summary.id.clone(),
                path: summary.path.clone(),
                role: "name".into(),
                line: 1,
                text: summary.name.clone().unwrap_or_default(),
            });
            if out.len() >= limit {
                return out;
            }
        }
        let Ok(text) = std::fs::read_to_string(&summary.path) else {
            continue;
        };
        for (index, line) in text.lines().enumerate() {
            if out.len() >= limit {
                return out;
            }
            let Ok(value) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            if value.get("type").and_then(Value::as_str) != Some("message") {
                continue;
            }
            let role = value
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let mut haystack = String::new();
            if let Some(blocks) = value.get("content").and_then(Value::as_array) {
                for block in blocks {
                    if let Some(text) = block.get("text").and_then(Value::as_str) {
                        haystack.push_str(text);
                    } else if let Some(content) = block.get("content").and_then(Value::as_str) {
                        haystack.push_str(content);
                    }
                }
            }
            if haystack.to_lowercase().contains(&needle) {
                let snippet: String = haystack.chars().take(200).collect();
                out.push(SessionMatch {
                    id: summary.id.clone(),
                    path: summary.path.clone(),
                    role,
                    line: index + 1,
                    text: snippet,
                });
            }
        }
    }
    out
}

/// Read a session transcript back into messages (all messages, no
/// compaction applied).
pub fn load_messages(path: &Path) -> Result<Vec<Message>, String> {
    Ok(load_transcript(path)?.messages)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ContentBlock;

    fn root() -> PathBuf {
        let root = std::env::temp_dir().join(format!("harmus-sess-{}", crate::util::short_id()));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn session_roundtrip() {
        let root = root();
        let s = Session::new(
            root.clone(),
            root.clone(),
            "mock/echo".into(),
            vec![],
            "sys".into(),
        );
        let m = Message::user_text("hello");
        s.persist_message(&m);
        s.add_usage(Usage {
            input_tokens: 10,
            output_tokens: 5,
        });

        let listed = list_sessions(&root);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].preview, "hello");
        assert_eq!(listed[0].model, "mock/echo");
        assert_eq!(listed[0].input_tokens, 10);

        let loaded = load_messages(&s.path).unwrap();
        assert_eq!(loaded.len(), 1);
        assert!(matches!(&loaded[0].content[0], ContentBlock::Text { text } if text == "hello"));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn interrupted_steps_are_recovered_on_resume() {
        use crate::plan::{Plan, PlanStep, StepStatus};
        let root = root();
        let s = Session::new(
            root.clone(),
            root.clone(),
            "mock/echo".into(),
            vec![],
            "sys".into(),
        );
        let mut plan = Plan::new("goal", vec![PlanStep::new("a"), PlanStep::new("b")]);
        plan.start(0, "research").unwrap();
        s.set_plan(plan);
        let path = s.path.clone();
        drop(s);

        let resumed = Session::resume(
            &path,
            root.clone(),
            root.clone(),
            vec![],
            "sys".into(),
            Some("mock/echo".into()),
        )
        .unwrap();
        assert_eq!(resumed.recovered_tasks(), 1);
        let plan = resumed.plan().unwrap();
        assert_eq!(plan.steps[0].status, StepStatus::Pending);
        assert!(plan.steps[0].note.contains("interrupted"));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn plan_and_name_are_persisted() {
        let root = root();
        let s = Session::new(
            root.clone(),
            root.clone(),
            "mock/echo".into(),
            vec![],
            "sys".into(),
        );
        s.push_message(Message::user_text("do the thing"));
        s.set_name("refactor parser");
        s.set_plan(crate::plan::Plan::new(
            "refactor",
            vec![crate::plan::PlanStep {
                title: "read".into(),
                status: crate::plan::StepStatus::Pending,
                note: String::new(),
                ..Default::default()
            }],
        ));
        s.set_task_summary("parser refactor in progress");

        let listed = list_sessions(&root);
        assert_eq!(listed[0].name.as_deref(), Some("refactor parser"));

        let resumed = Session::resume(
            &s.path,
            root.clone(),
            root.clone(),
            vec![],
            "sys".into(),
            Some("mock/echo".into()),
        )
        .unwrap();
        assert_eq!(resumed.message_count(), 1);
        assert_eq!(resumed.plan().unwrap().steps.len(), 1);
        assert_eq!(
            resumed.task_summary().as_deref(),
            Some("parser refactor in progress")
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn rename_search_and_delete() {
        let root = root();
        let s = Session::new(
            root.clone(),
            root.clone(),
            "mock/echo".into(),
            vec![],
            "sys".into(),
        );
        s.push_message(Message::user_text("investigate the flaky test"));
        s.push_message(Message::assistant(vec![ContentBlock::text(
            "found a race in worker.rs",
        )]));

        let renamed = rename_session(&root, &s.id[..6], "flaky test").unwrap();
        assert_eq!(renamed.name.as_deref(), Some("flaky test"));

        let matches = search_sessions(&root, "race", 10);
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].role, "assistant");
        let by_name = search_sessions(&root, "flaky", 10);
        assert!(by_name.iter().any(|m| m.role == "name"));

        let deleted = delete_session(&root, &s.id).unwrap();
        assert_eq!(deleted.id, s.id);
        assert!(list_sessions(&root).is_empty());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn compaction_records_apply_on_resume() {
        let root = root();
        let s = Session::new(
            root.clone(),
            root.clone(),
            "mock/echo".into(),
            vec![],
            "sys".into(),
        );
        for i in 0..6 {
            s.push_message(Message::user_text(format!("request {i}")));
            s.push_message(Message::assistant(vec![ContentBlock::text(format!(
                "answer {i}"
            ))]));
        }
        let kept = s.messages()[4..].to_vec();
        s.replace_history(kept);
        s.record_compaction("earlier work", 4, 8, 100, 50);
        let resumed = Session::resume(
            &s.path,
            root.clone(),
            root.clone(),
            vec![],
            "sys".into(),
            Some("mock/echo".into()),
        )
        .unwrap();
        let history = resumed.messages();
        assert_eq!(history.len(), 9);
        assert!(
            matches!(&history[0].content[0], ContentBlock::Text { text } if text.contains("earlier work"))
        );
        assert_eq!(resumed.message_count(), 9);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn tracks_file_changes_and_reads() {
        let root = root();
        let s = Session::new(
            root.clone(),
            root.clone(),
            "mock/echo".into(),
            vec![],
            "sys".into(),
        );
        s.record_change(
            Path::new("src/a.rs"),
            "modified",
            "edit",
            Some("old"),
            Some("new"),
        );
        assert_eq!(s.changes().len(), 1);
        assert_ne!(s.changes()[0].before_hash, s.changes()[0].after_hash);
        assert!(s.was_changed(Path::new("src/a.rs")));

        let file = root.join("read.txt");
        std::fs::write(&file, "x").unwrap();
        assert!(!s.was_read(&file));
        s.mark_read(&file);
        assert!(s.was_read(&file));

        s.set_pre_dirty(vec![file.clone()]);
        assert!(s.is_pre_dirty(&file));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn task_workspace_groups_changes_and_persists() {
        let root = root();
        let s = Session::new(
            root.clone(),
            root.clone(),
            "mock/echo".into(),
            vec![],
            "sys".into(),
        );
        let task = s.begin_task("refactor parser");
        s.record_change(
            Path::new("src/parser.rs"),
            "modified",
            "edit",
            Some("old"),
            Some("new"),
        );
        let changes = s.changes();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].task_id.as_deref(), Some(task.id.as_str()));
        assert_eq!(s.task_list()[0].files, vec!["src/parser.rs".to_string()]);
        assert!(s.current_task().is_some());
        let ended = s.end_task("completed").unwrap();
        assert_eq!(ended.status, "completed");
        assert!(s.current_task().is_none());

        let resumed = Session::resume(
            &s.path,
            root.clone(),
            root.clone(),
            vec![],
            "sys".into(),
            Some("mock/echo".into()),
        )
        .unwrap();
        assert_eq!(resumed.task_list().len(), 1);
        assert_eq!(resumed.task_list()[0].title, "refactor parser");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn record_change_creates_a_restorable_checkpoint() {
        let root = root();
        let s = Session::new(
            root.clone(),
            root.clone(),
            "mock/echo".into(),
            vec![],
            "sys".into(),
        );
        let path = root.join("a.txt");
        std::fs::write(&path, "before").unwrap();
        s.record_change(&path, "modified", "edit", Some("before"), Some("after"));
        std::fs::write(&path, "after").unwrap();
        let report = crate::checkpoint::restore(&root, &s.id, false).unwrap();
        assert_eq!(report.restored, vec!["a.txt".to_string()]);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "before");
        assert!(s.checkpoint_error().is_none());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn resume_restores_changes_and_verification_coverage() {
        let root = root();
        let s = Session::new(
            root.clone(),
            root.clone(),
            "mock/echo".into(),
            vec![],
            "sys".into(),
        );
        s.record_change(Path::new("a.rs"), "modified", "edit", Some("a"), Some("b"));
        s.record_verification(&VerificationReport::not_run());
        let resumed = Session::resume(
            &s.path,
            root.clone(),
            root.clone(),
            vec![],
            "sys".into(),
            Some("mock/echo".into()),
        )
        .unwrap();
        assert_eq!(resumed.changes().len(), 1);
        assert!(resumed.verification().is_some());
        assert!(resumed.verification_is_current());
        resumed.record_change(Path::new("b.rs"), "modified", "edit", Some("a"), Some("b"));
        assert!(!resumed.verification_is_current());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn resume_restores_the_task_summary() {
        let root = root();
        let s = Session::new(
            root.clone(),
            root.clone(),
            "mock/echo".into(),
            vec![],
            "sys".into(),
        );
        s.set_task_summary("finish the parser and run the fixture tests");
        let resumed = Session::resume(
            &s.path,
            root.clone(),
            root.clone(),
            vec![],
            "sys".into(),
            Some("mock/echo".into()),
        )
        .unwrap();
        assert_eq!(
            resumed.task_summary().as_deref(),
            Some("finish the parser and run the fixture tests")
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn verification_tracks_changes_made_in_the_same_second() {
        let root = root();
        let s = Session::new(
            root.clone(),
            root.clone(),
            "mock/echo".into(),
            vec![],
            "sys".into(),
        );
        s.record_change(Path::new("a.rs"), "modified", "edit", Some("a"), Some("b"));
        assert!(!s.verification_is_current());
        s.record_verification(&VerificationReport::not_run());
        assert!(s.verification_is_current());
        s.record_change(Path::new("b.rs"), "modified", "edit", Some("a"), Some("b"));
        assert!(
            !s.verification_is_current(),
            "a change after verification must invalidate it even in the same second"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }
}
