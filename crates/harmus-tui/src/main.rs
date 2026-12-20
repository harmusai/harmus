//! harmus-tui — the Harmus interactive terminal UI, built with OpenTUI.
//!
//! A split-footer transcript with markdown rendering, syntax highlighting,
//! collapsible tool output, streaming status, input history, multiline
//! input, and session management. Harmus is an independent project.

mod render;

use harmus_core::agent::{provider_for, run_planning_turn, run_turn, AgentEvent, AgentHooks};
use harmus_core::config::Config;
use harmus_core::context::load_context_files;
use harmus_core::plan::Plan;
use harmus_core::security::ApprovalRequest;
use harmus_core::session::{self, Session};
use harmus_core::system::build_system_prompt;
use harmus_core::verify::VerificationReport;
use opentui::native::MouseTracking;
use opentui::prelude::*;
use opentui::split::{Scrollback, SnapshotOptions, SplitFooter};
use render::{
    render_markdown, status_line, tool_output_lines, History, StatusInfo, StyleKey, StyledLine,
};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

const FOOTER_HEIGHT: u16 = 8;
const TICK_FPS: f64 = 30.0;
const REPLAY_MIN_INTERVAL: Duration = Duration::from_millis(60);
const MAX_ENTRIES: usize = 1000;
const COLLAPSED_LINES: usize = 3;

#[derive(Clone, PartialEq)]
enum EntryKind {
    Info,
    User,
    Assistant,
    Tool {
        name: String,
        error: bool,
        done: bool,
    },
    Plan,
    Diff,
    Review,
    Notice,
    Error,
    Verification {
        ok: bool,
    },
}

#[derive(Clone)]
struct Entry {
    kind: EntryKind,
    label: String,
    text: String,
    expanded: bool,
}

impl Entry {
    fn new(kind: EntryKind, label: impl Into<String>, text: impl Into<String>) -> Entry {
        Entry {
            kind,
            label: label.into(),
            text: text.into(),
            expanded: false,
        }
    }
}

#[derive(Clone)]
struct Ui {
    entries: Rc<RefCell<Vec<Entry>>>,
    dirty: Rc<Cell<bool>>,
    last_replay: Rc<Cell<Instant>>,
    running: Rc<Cell<bool>>,
    spinner: Rc<Cell<usize>>,
    expand_all: Rc<Cell<bool>>,
    approval: Rc<RefCell<Option<mpsc::Sender<bool>>>>,
}

impl Ui {
    fn push(&self, entry: Entry) {
        let mut entries = self.entries.borrow_mut();
        if entries.len() >= MAX_ENTRIES {
            let excess = entries.len() - MAX_ENTRIES + 1;
            entries.drain(0..excess);
        }
        entries.push(entry);
        drop(entries);
        self.dirty.set(true);
    }

    fn info(&self, text: impl Into<String>) {
        self.push(Entry::new(EntryKind::Info, "", text));
    }

    fn error(&self, text: impl Into<String>) {
        self.push(Entry::new(EntryKind::Error, "", text));
    }
}

type SharedSession = Rc<RefCell<Arc<Session>>>;

enum UiMsg {
    Event(AgentEvent),
    Done(Box<Result<harmus_core::agent::TurnOutcome, String>>),
    PlanDone(Result<Plan, String>),
    Verification(VerificationReport),
    Compacted(Result<Option<harmus_core::compact::CompactionOutcome>, String>),
    Review(Result<harmus_core::review::ReviewReport, String>),
    Approval(ApprovalRequest, mpsc::Sender<bool>),
}

fn stage<T>(name: &str, result: opentui::Result<T>) -> opentui::Result<T> {
    result.map_err(|error| {
        use std::io::Write;
        // stderr may be the hung-up terminal, so report without eprintln!'s panic.
        let _ = writeln!(std::io::stderr(), "harmus-tui: {name}: {error}");
        if let opentui::Error::Io(io) = &error {
            if cfg!(unix) {
                match io.raw_os_error() {
                    Some(5) => {
                        let _ = writeln!(
                            std::io::stderr(),
                            "harmus-tui: the terminal reported EIO. It was probably closed, or its parent process exited while the TUI was starting."
                        );
                    }
                    Some(25) => {
                        let _ = writeln!(
                            std::io::stderr(),
                            "harmus-tui: stdin and stdout must both be a terminal. Run harmus-tui from an interactive terminal."
                        );
                    }
                    _ => {}
                }
            }
        }
        error
    })
}

fn main() -> opentui::Result<()> {
    let mut args = std::env::args().skip(1);
    let mut model: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut resume: Option<String> = None;
    let mut continue_last = false;
    let mut initial: Option<String> = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--model" | "-m" => model = args.next(),
            "--cwd" => cwd = args.next(),
            "--resume" | "-r" => resume = args.next(),
            "--continue" | "-c" => continue_last = true,
            "--help" | "-h" => {
                println!(
                    "harmus-tui [--model provider/model] [--cwd dir] [--resume id | --continue] [initial prompt]"
                );
                return Ok(());
            }
            _ => initial = Some(arg),
        }
    }
    let cwd = cwd
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    let cwd = harmus_core::util::absolute(&cwd);
    let config = Config::load(&cwd);

    if continue_last && resume.is_none() {
        resume = session::list_sessions(&config.project_root)
            .first()
            .map(|s| s.id.clone());
    }

    let resumed = resume
        .as_deref()
        .and_then(|id| session::find_session(&config.project_root, id));
    let session = if let Some(summary) = resumed.as_ref() {
        let context_files = load_context_files(&cwd);
        let ignore_patterns = harmus_core::ignore::harmusignore_patterns(&config.project_root);
        let system_prompt = build_system_prompt(&cwd, &context_files, &[], &ignore_patterns);
        match Session::resume(
            &summary.path,
            cwd.clone(),
            config.project_root.clone(),
            context_files,
            system_prompt,
            model.clone(),
        ) {
            Ok(session) => Arc::new(session),
            Err(e) => {
                eprintln!("harmus-tui: cannot resume {}: {e}", summary.id);
                std::process::exit(1);
            }
        }
    } else {
        let resolved = match config.resolve_model(model.as_deref()) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("harmus-tui: cannot start: {e}");
                eprintln!(
                    "  pick a model:  harmus models            (then: harmus-tui --model <id>)"
                );
                eprintln!(
                    "  or set a key:  export ANTHROPIC_API_KEY=... / OPENAI_API_KEY=... etc."
                );
                std::process::exit(1);
            }
        };
        let context_files = load_context_files(&cwd);
        let ignore_patterns = harmus_core::ignore::harmusignore_patterns(&config.project_root);
        let system_prompt = build_system_prompt(&cwd, &context_files, &[], &ignore_patterns);
        Arc::new(Session::new(
            cwd.clone(),
            config.project_root.clone(),
            resolved.id(),
            context_files,
            system_prompt,
        ))
    };
    if let Ok(resolved) = config.resolve_model(Some(&session.model_id())) {
        session.set_context_window(config.context_window_for(&resolved));
    }
    session.set_pre_dirty(harmus_core::git::dirty_paths(&config.project_root));

    let session: SharedSession = Rc::new(RefCell::new(session));

    let mut options = AppOptions {
        exit_on_ctrl_c: false,
        ..AppOptions::default()
    };
    options.host.split_footer = Some(FOOTER_HEIGHT);
    options.host.terminal.mouse = MouseTracking::Off;
    let app = stage("cannot initialize the terminal", App::new(options))?;
    let theme = app.theme();
    let footer = SplitFooter::of(app.session()).expect("the app runs in a split footer");
    let scrollback = stage("cannot initialize the scrollback", Scrollback::new(&app))?;

    let status = Text::new(&app, "").fg(theme.muted);
    let detail = Text::new(&app, "").fg(theme.muted);
    let prompt = Textarea::new(&app)
        .placeholder("Ask Harmus…  Enter sends · Shift+Enter adds a line · /help")
        .height(3)
        .bind("enter", EditorAction::Submit)
        .bind("linefeed", EditorAction::Submit)
        .bind("shift+enter", EditorAction::Newline)
        .bind("ctrl+j", EditorAction::Newline);
    app.root()
        .padding_x(1)
        .child(
            &View::new(&app)
                .border(BorderStyle::Rounded)
                .border_color(theme.accent)
                .child(&prompt),
        )
        .child(&status)
        .child(&detail);

    let ui = Ui {
        entries: Rc::new(RefCell::new(Vec::new())),
        dirty: Rc::new(Cell::new(false)),
        last_replay: Rc::new(Cell::new(Instant::now())),
        running: Rc::new(Cell::new(false)),
        spinner: Rc::new(Cell::new(0)),
        expand_all: Rc::new(Cell::new(false)),
        approval: Rc::new(RefCell::new(None)),
    };
    let history = Rc::new(RefCell::new(History::default()));

    // Banner and any resumed transcript.
    {
        let session = session.borrow().clone();
        ui.info(format!(
            "Harmus v{} · model {} · {}",
            harmus_core::VERSION,
            session.model_id(),
            cwd.display()
        ));
        ui.info(format!(
            "{} markdown context file(s) · /help for commands · Esc cancels a run or quits",
            session.context_files.len()
        ));
        if resumed.is_some() {
            ui.info(format!(
                "resumed session {} — {} message(s)",
                session.id,
                session.message_count()
            ));
            load_transcript_entries(&ui, &session);
        }
    }

    let (tx, rx) = mpsc::channel::<UiMsg>();

    // Submit handler.
    {
        let tx = tx.clone();
        let footer = footer.clone();
        let session = session.clone();
        let config = config.clone();
        let ui = ui.clone();
        let status = status.clone();
        let detail = detail.clone();
        let history = history.clone();
        let prompt_widget = prompt.clone();
        prompt.clone().on_submit(move |cx, value| {
            let line = value.trim().to_owned();
            prompt_widget.set_text("");
            if line.is_empty() {
                return;
            }
            if let Some(reply) = ui.approval.borrow_mut().take() {
                let approved = matches!(line.to_lowercase().as_str(), "y" | "yes");
                let _ = reply.send(approved);
                ui.info(if approved { "approved".to_string() } else { "denied".to_string() });
                detail.set_text(" Enter sends · Shift+Enter adds a line · /help");
                return;
            }
            history.borrow_mut().push(&line);
            history.borrow_mut().reset();
            if line.starts_with('/') {
                let (cmd, rest) = line.split_once(' ').unwrap_or((line.as_str(), ""));
                match cmd {
                    "/quit" | "/exit" => {
                        check(cx, footer.leave());
                        cx.quit();
                    }
                    "/help" => {
                        for text in [
                            "/model [id] — show or switch the model",
                            "/plan [goal] — show the plan, or produce one without changing files",
                            "/verify — run the project's checks",
                            "/compact — compact the conversation now",
                            "/context — list loaded markdown context files",
                            "/status — session, model, context and token usage",
                            "/sessions — recent sessions · /resume <id> to continue one",
                            "/summary <text> — set a persistent task summary",
                            "/git — working-tree summary",
                            "/diff [path] — view changes made this session",
                            "/review — review current changes without modifying files",
                            "/checkpoint [restore] — list or restore agent-generated changes",
                            "/expand — toggle collapsed tool output (Ctrl+O)",
                            "/clear — clear the transcript view",
                            "/quit — leave (Esc also works)",
                            "keys: Enter send · Shift+Enter newline · Ctrl+P/N history · Ctrl+O expand · Esc cancel",
                        ] {
                            ui.info(text.to_string());
                        }
                    }
                    "/model" => {
                        if rest.trim().is_empty() {
                            ui.info(format!("current model: {}", session.borrow().model_id()));
                        } else {
                            let want = rest.trim();
                            match config.resolve_model(Some(want)) {
                                Ok(r) => {
                                    let current = session.borrow().clone();
                                    current.set_model_id(&r.id());
                                    current.set_context_window(config.context_window_for(&r));
                                    ui.info(format!("model switched to {}", r.id()));
                                    status.set_text(" model switched");
                                }
                                Err(e) => ui.error(format!("model switch failed: {e}")),
                            }
                        }
                    }
                    "/plan" => {
                        if rest.trim().is_empty() {
                            match session.borrow().plan() {
                                Some(plan) => ui.push(Entry::new(EntryKind::Plan, "", plan.render())),
                                None => ui.info("no plan yet — /plan <goal> to make one"),
                            }
                        } else if ui.running.get() {
                            ui.error("a turn is already running — Esc cancels it");
                        } else {
                            let goal = rest.trim().to_string();
                            ui.info(format!("planning: {goal}"));
                            ui.running.set(true);
                            status.set_text(" planning…");
                            spawn_plan(tx.clone(), session.borrow().clone(), config.clone(), goal);
                        }
                    }
                    "/verify" => {
                        if ui.running.get() {
                            ui.error("a turn is already running — Esc cancels it");
                        } else {
                            ui.running.set(true);
                            status.set_text(" verifying…");
                            spawn_verify(tx.clone(), session.borrow().clone(), config.clone());
                        }
                    }
                    "/compact" => {
                        if ui.running.get() {
                            ui.error("a turn is already running — Esc cancels it");
                        } else {
                            ui.running.set(true);
                            status.set_text(" compacting…");
                            spawn_compact(tx.clone(), session.borrow().clone(), config.clone());
                        }
                    }
                    "/context" => {
                        for f in session.borrow().context_files.iter() {
                            ui.info(format!("{} [{}]", f.path.display(), f.role));
                        }
                    }
                    "/status" => {
                        let current = session.borrow().clone();
                        let usage = current.usage_snapshot();
                        let tokens = harmus_core::compact::history_tokens(&current.messages(), &current.system_prompt);
                        ui.info(format!(
                            "session {} · model {} · {} message(s) · {} / {} tokens ({:.0}%) · {} in / {} out",
                            current.id,
                            current.model_id(),
                            current.message_count(),
                            tokens,
                            current.context_window(),
                            tokens as f64 / current.context_window().max(1) as f64 * 100.0,
                            usage.input_tokens,
                            usage.output_tokens
                        ));
                        ui.info(format!("transcript: {}", current.path.display()));
                        if let Some(plan) = current.plan() {
                            ui.push(Entry::new(EntryKind::Plan, "", plan.render()));
                        }
                    }
                    "/sessions" => {
                        let root = config.project_root.clone();
                        for summary in session::list_sessions(&root).iter().take(12) {
                            ui.info(format!(
                                "{} · {} · {} msgs · {}",
                                summary.id,
                                summary.name.clone().unwrap_or_else(|| summary.model.clone()),
                                summary.message_count,
                                summary.preview
                            ));
                        }
                    }
                    "/resume" => {
                        if rest.trim().is_empty() {
                            ui.error("usage: /resume <id>");
                        } else {
                            let root = config.project_root.clone();
                            match session::find_session(&root, rest.trim()) {
                                Some(summary) => {
                                    let context_files = load_context_files(&cwd);
                                    let ignore_patterns = harmus_core::ignore::harmusignore_patterns(&root);
                                    let system_prompt = build_system_prompt(&cwd, &context_files, &[], &ignore_patterns);
                                    match Session::resume(
                                        &summary.path,
                                        cwd.clone(),
                                        root.clone(),
                                        context_files,
                                        system_prompt,
                                        None,
                                    ) {
                                        Ok(resumed) => {
                                            if let Ok(resolved) = config.resolve_model(Some(&resumed.model_id())) {
                                                resumed.set_context_window(config.context_window_for(&resolved));
                                            }
                                            let resumed = Arc::new(resumed);
                                            *session.borrow_mut() = resumed.clone();
                                            ui.entries.borrow_mut().clear();
                                            ui.info(format!("resumed session {} — {}", resumed.id, resumed.model_id()));
                                            load_transcript_entries(&ui, &resumed);
                                            ui.dirty.set(true);
                                        }
                                        Err(e) => ui.error(format!("resume failed: {e}")),
                                    }
                                }
                                None => ui.error(format!("no session matching `{}`", rest.trim())),
                            }
                        }
                    }
                    "/summary" => {
                        if rest.trim().is_empty() {
                            match session.borrow().task_summary() {
                                Some(text) => ui.info(text),
                                None => ui.info("no task summary set"),
                            }
                        } else {
                            session.borrow().set_task_summary(rest.trim());
                            ui.info("task summary saved");
                        }
                    }
                    "/git" => match harmus_core::git::summary(&cwd) {
                        Some(summary) => ui.push(Entry::new(EntryKind::Info, "", summary)),
                        None => ui.info("not a git repository"),
                    },
                    "/diff" => {
                        let current = session.borrow().clone();
                        let only = (!rest.trim().is_empty()).then(|| rest.trim().to_string());
                        let diff = collect_diff(&current, only.as_deref());
                        if diff.trim().is_empty() {
                            ui.info("no changes to show");
                        } else {
                            ui.push(Entry::new(EntryKind::Diff, "", diff));
                        }
                    }
                    "/review" => {
                        if ui.running.get() {
                            ui.error("a turn is already running — Esc cancels it");
                        } else {
                            ui.running.set(true);
                            status.set_text(" reviewing… (Esc cancels)");
                            spawn_review(tx.clone(), config.clone(), session.borrow().clone());
                        }
                    }
                    "/checkpoint" => {
                        let current = session.borrow().clone();
                        if rest.trim() == "restore" {
                            match harmus_core::checkpoint::restore(&current.root, &current.id, false) {
                                Ok(report) => {
                                    if report.conflicts.is_empty() {
                                        ui.push(Entry::new(
                                            EntryKind::Info,
                                            "",
                                            report.render(),
                                        ));
                                    } else {
                                        ui.push(Entry::new(
                                            EntryKind::Error,
                                            "",
                                            report.render(),
                                        ));
                                    }
                                }
                                Err(e) => ui.error(format!("restore failed: {e}")),
                            }
                        } else {
                            let entries =
                                harmus_core::checkpoint::list(&current.root, &current.id);
                            if entries.is_empty() {
                                ui.info("no checkpoints for this session");
                            }
                            for entry in entries {
                                ui.info(format!(
                                    "[{}] {} ({}, {})",
                                    entry.action, entry.relative, entry.tool, entry.at
                                ));
                            }
                        }
                    },
                    "/expand" => {
                        let next = !ui.expand_all.get();
                        ui.expand_all.set(next);
                        ui.dirty.set(true);
                        ui.info(if next { "tool output expanded" } else { "tool output collapsed" });
                    }
                    "/clear" => {
                        ui.entries.borrow_mut().clear();
                        ui.dirty.set(true);
                    }
                    other => ui.error(format!("unknown command {other}")),
                }
                return;
            }

            if ui.running.get() {
                ui.error("a turn is already running — Esc cancels it");
                return;
            }
            ui.push(Entry::new(EntryKind::User, "", line.clone()));
            ui.running.set(true);
            status.set_text(" working… (Esc cancels)");
            spawn_turn(tx.clone(), session.borrow().clone(), config.clone(), line);
        });
    }

    // Streaming: drain worker messages and repaint.
    {
        let ui = ui.clone();
        let footer = footer.clone();
        let scrollback = scrollback.clone();
        let status = status.clone();
        let detail = detail.clone();
        let theme = app.theme();
        let session = session.clone();
        let config = config.clone();
        let _tick = app.on_animation_tick(TICK_FPS, move |_cx, _tick| {
            let mut changed = false;
            while let Ok(msg) = rx.try_recv() {
                changed = true;
                match msg {
                    UiMsg::Event(event) => apply_event(&ui, event),
                    UiMsg::Done(result) => {
                        ui.running.set(false);
                        match *result {
                            Ok(outcome) => {
                                let usage = outcome.usage;
                                ui.info(format!(
                                    "done: {} turn(s), {} tool call(s), {} in / {} out tokens",
                                    outcome.turns,
                                    outcome.tool_calls,
                                    usage.input_tokens,
                                    usage.output_tokens
                                ));
                                match outcome.verified {
                                    Some(false) => ui
                                        .error("verification failed — the changes are not verified"),
                                    Some(true) => ui.info("verified"),
                                    None => {
                                        if !outcome.changes.is_empty() {
                                            ui.push(Entry::new(
                                                EntryKind::Notice,
                                                "",
                                                format!(
                                                    "{} file(s) changed; these changes are unverified",
                                                    outcome.changes.len()
                                                ),
                                            ));
                                        }
                                    }
                                }
                                if let Some(report) = &outcome.report {
                                    for issue in &report.remaining {
                                        ui.push(Entry::new(
                                            EntryKind::Notice,
                                            "",
                                            format!("remaining: {issue}"),
                                        ));
                                    }
                                }
                            }
                            Err(e) => {
                                if e == "cancelled" {
                                    ui.push(Entry::new(EntryKind::Notice, "", "cancelled"));
                                } else {
                                    ui.error(e);
                                }
                            }
                        }
                    }
                    UiMsg::PlanDone(Ok(plan)) => {
                        ui.running.set(false);
                        ui.push(Entry::new(EntryKind::Plan, "", plan.render()));
                    }
                    UiMsg::PlanDone(Err(e)) => {
                        ui.running.set(false);
                        ui.error(format!("planning failed: {e}"));
                    }
                    UiMsg::Verification(report) => {
                        ui.running.set(false);
                        ui.push(Entry::new(
                            EntryKind::Verification { ok: report.ok },
                            "",
                            report.render(),
                        ));
                    }
                    UiMsg::Review(Ok(report)) => {
                        ui.running.set(false);
                        ui.push(Entry::new(EntryKind::Review, "", report.render()));
                    }
                    UiMsg::Review(Err(e)) => {
                        ui.running.set(false);
                        ui.error(format!("review failed: {e}"));
                    }
                    UiMsg::Compacted(Ok(Some(outcome))) => {
                        ui.running.set(false);
                        ui.push(Entry::new(
                            EntryKind::Notice,
                            "",
                            format!(
                                "compacted {} message(s), kept {} ({} → {} tokens)",
                                outcome.removed,
                                outcome.kept,
                                outcome.before_tokens,
                                outcome.after_tokens
                            ),
                        ));
                    }
                    UiMsg::Compacted(Ok(None)) => {
                        ui.running.set(false);
                        ui.info("nothing to compact");
                    }
                    UiMsg::Compacted(Err(e)) => {
                        ui.running.set(false);
                        ui.error(format!("compaction failed: {e}"));
                    }
                    UiMsg::Approval(request, reply) => {
                        ui.push(Entry::new(
                            EntryKind::Notice,
                            "",
                            format!(
                                "approval needed ({}): {}\n  type y or n and press Enter",
                                request.detail, request.command
                            ),
                        ));
                        *ui.approval.borrow_mut() = Some(reply);
                        detail.set_text(" approval needed — type y or n and press Enter");
                    }
                }
            }

            let running = ui.running.get();
            if running {
                ui.spinner.set(ui.spinner.get().wrapping_add(1));
            }
            if changed || running {
                let current = session.borrow().clone();
                let usage = current.usage_snapshot();
                let tokens = harmus_core::compact::history_tokens(
                    &current.messages(),
                    &current.system_prompt,
                );
                let plan = current.plan().map(|p| p.summary_line());
                let kind = config
                    .resolve_model(Some(&current.model_id()))
                    .map(|r| format!("{:?}", r.kind()).to_lowercase())
                    .unwrap_or_else(|_| "api".into());
                let spinner =
                    ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"][ui.spinner.get() % 10];
                status.set_text(status_line(&StatusInfo {
                    model: &current.model_id(),
                    provider_kind: &kind,
                    context_percent: tokens as f64 / current.context_window().max(1) as f64 * 100.0,
                    input_tokens: usage.input_tokens,
                    output_tokens: usage.output_tokens,
                    running,
                    spinner,
                    plan: plan.as_deref(),
                    session: Some(&current.id),
                }));
            }

            if (changed || ui.dirty.get()) && ui.last_replay.get().elapsed() >= REPLAY_MIN_INTERVAL
            {
                ui.dirty.set(false);
                ui.last_replay.set(Instant::now());
                replay(&footer, &scrollback, &ui, &theme);
            }
        });
    }

    // Keys.
    {
        let footer = footer.clone();
        let ui = ui.clone();
        let session = session.clone();
        let status = status.clone();
        let detail = detail.clone();
        let history = history.clone();
        let prompt_widget = prompt.clone();
        app.on_key_capture(move |cx, key| {
            if key.matches("escape") || key.matches("ctrl+c") {
                if ui.running.get() {
                    session.borrow().cancel.store(true, Ordering::Relaxed);
                    status.set_text(" cancelling…");
                } else {
                    check(cx, footer.leave());
                    cx.quit();
                }
                cx.stop_propagation();
            } else if key.matches("ctrl+l") {
                ui.dirty.set(true);
                cx.stop_propagation();
            } else if key.matches("ctrl+o") {
                let next = !ui.expand_all.get();
                ui.expand_all.set(next);
                ui.dirty.set(true);
                detail.set_text(if next {
                    " tool output expanded"
                } else {
                    " tool output collapsed"
                });
                cx.stop_propagation();
            } else if key.matches("ctrl+p") {
                if let Some(text) = history.borrow_mut().previous(&prompt_widget.text()) {
                    prompt_widget.set_text(&text);
                }
                cx.stop_propagation();
            } else if key.matches("ctrl+n") {
                if let Some(text) = history.borrow_mut().next() {
                    prompt_widget.set_text(&text);
                }
                cx.stop_propagation();
            } else if key.matches("ctrl+g") {
                match harmus_core::git::summary(&session.borrow().cwd) {
                    Some(summary) => ui.push(Entry::new(EntryKind::Info, "", summary)),
                    None => ui.info("not a git repository"),
                }
                cx.stop_propagation();
            }
        });
    }

    // Resizing repaints the full transcript.
    {
        let ui = ui.clone();
        app.on_resize(move |_cx, _w, _h| {
            ui.dirty.set(true);
        });
    }

    prompt.focus();

    if let Some(text) = initial {
        ui.push(Entry::new(EntryKind::User, "", text.clone()));
        ui.running.set(true);
        status.set_text(" working… (Esc cancels)");
        spawn_turn(tx.clone(), session.borrow().clone(), config.clone(), text);
    }

    stage("terminal session failed", app.run())
}

fn apply_event(ui: &Ui, event: AgentEvent) {
    match event {
        AgentEvent::TurnStart { .. } => {
            ui.push(Entry::new(EntryKind::Assistant, "", ""));
        }
        AgentEvent::TextDelta { text } => {
            let mut entries = ui.entries.borrow_mut();
            if let Some(last) = entries
                .iter_mut()
                .rev()
                .find(|e| matches!(e.kind, EntryKind::Assistant))
            {
                last.text.push_str(&text);
            } else {
                entries.push(Entry::new(EntryKind::Assistant, "", text));
            }
            drop(entries);
            ui.dirty.set(true);
        }
        AgentEvent::ToolStart { name, input } => {
            let preview = harmus_core::tools::input_preview(&name, &input);
            ui.push(Entry::new(
                EntryKind::Tool {
                    name: name.clone(),
                    error: false,
                    done: false,
                },
                format!("{name} — {}", truncate_chars(&preview, 100)),
                "",
            ));
        }
        AgentEvent::ToolEnd {
            name,
            output,
            error,
            duration_ms,
        } => {
            let mut entries = ui.entries.borrow_mut();
            if let Some(entry) = entries.iter_mut().rev().find(
                |e| matches!(&e.kind, EntryKind::Tool { name: n, done: false, .. } if *n == name),
            ) {
                entry.text = output;
                entry.kind = EntryKind::Tool {
                    name,
                    error,
                    done: true,
                };
                let _ = duration_ms;
            }
            drop(entries);
            ui.dirty.set(true);
        }
        AgentEvent::Plan { plan } => {
            if let Some(plan) = Plan::from_json(&plan) {
                ui.push(Entry::new(EntryKind::Plan, "", plan.render()));
            }
        }
        AgentEvent::Compaction {
            removed,
            kept,
            before_tokens,
            after_tokens,
        } => {
            ui.push(Entry::new(
                EntryKind::Notice,
                "",
                format!("compacted {removed} message(s), kept {kept} ({before_tokens} → {after_tokens} tokens)"),
            ));
        }
        AgentEvent::Verification {
            ok,
            skipped,
            summary,
        } => {
            if !skipped {
                ui.push(Entry::new(EntryKind::Verification { ok }, "", summary));
            }
        }
        AgentEvent::Notice { text } => ui.push(Entry::new(EntryKind::Notice, "", text)),
        AgentEvent::Subagent {
            role,
            status,
            summary,
        } => ui.push(Entry::new(
            EntryKind::Notice,
            "",
            format!("subagent {role} {status}: {summary}"),
        )),
        AgentEvent::Usage { .. } | AgentEvent::TurnEnd { .. } => {}
    }
}

fn collect_diff(session: &Session, only: Option<&str>) -> String {
    let mut out = String::new();
    let mut paths: Vec<(String, String)> = session
        .changes()
        .into_iter()
        .map(|change| (change.path, change.action))
        .collect();
    if let Some(only) = only {
        paths.retain(|(path, _)| path.ends_with(only));
        if paths.is_empty() {
            paths.push((only.to_string(), "modified".into()));
        }
    }
    for (path, action) in paths {
        let rel = std::path::Path::new(&path)
            .strip_prefix(&session.root)
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|_| path.clone());
        let diff =
            harmus_core::git::diff(&session.cwd, false, Some(&rel), false).unwrap_or_default();
        if !diff.trim().is_empty() {
            out.push_str(&diff);
            if !out.ends_with('\n') {
                out.push('\n');
            }
        } else if action == "created" || action == "updated" {
            if let Ok(text) = std::fs::read_to_string(&path) {
                out.push_str(&format!("--- /dev/null\n+++ b/{rel}\n"));
                for line in text.lines().take(2000) {
                    out.push('+');
                    out.push_str(line);
                    out.push('\n');
                }
            }
        }
    }
    if out.trim().is_empty() {
        out = harmus_core::git::diff(&session.cwd, false, only, false).unwrap_or_default();
    }
    harmus_core::util::truncate_str(&out, 200 * 1024).to_string()
}

fn spawn_review(tx: mpsc::Sender<UiMsg>, config: Config, session: Arc<Session>) {
    std::thread::spawn(move || {
        session.cancel.store(false, Ordering::Relaxed);
        let result = (|| -> Result<harmus_core::review::ReviewReport, String> {
            let resolved =
                config.resolve_task_model(harmus_core::config::TaskKind::Review, None)?;
            let provider = provider_for(&resolved);
            harmus_core::review::review(
                &config.project_root,
                &config,
                provider.as_ref(),
                false,
                &[],
                "",
                &session.cancel,
            )
        })();
        let _ = tx.send(UiMsg::Review(result));
    });
}

fn spawn_turn(tx: mpsc::Sender<UiMsg>, session: Arc<Session>, config: Config, prompt: String) {
    std::thread::spawn(move || {
        let event_tx = tx.clone();
        let approval_tx = tx.clone();
        let result = (|| -> Result<harmus_core::agent::TurnOutcome, String> {
            let resolved = config.resolve_task_model(
                harmus_core::config::TaskKind::Implementation,
                Some(&session.model_id()),
            )?;
            session.set_context_window(config.context_window_for(&resolved));
            let provider = provider_for(&resolved);
            let mut hooks = AgentHooks {
                emit: Box::new(move |event: AgentEvent| {
                    let _ = event_tx.send(UiMsg::Event(event));
                }),
                external: None,
                approve: Some(Box::new(move |request: &ApprovalRequest| {
                    let (reply_tx, reply_rx) = mpsc::channel();
                    if approval_tx
                        .send(UiMsg::Approval(request.clone(), reply_tx))
                        .is_err()
                    {
                        return false;
                    }
                    reply_rx
                        .recv_timeout(Duration::from_secs(120))
                        .unwrap_or(false)
                })),
            };
            run_turn(
                &session,
                provider.as_ref(),
                &config,
                &[],
                &prompt,
                &mut hooks,
            )
        })();
        let _ = tx.send(UiMsg::Done(Box::new(result)));
    });
}

fn spawn_plan(tx: mpsc::Sender<UiMsg>, session: Arc<Session>, config: Config, goal: String) {
    std::thread::spawn(move || {
        let event_tx = tx.clone();
        let result = (|| -> Result<Plan, String> {
            let resolved = config.resolve_task_model(
                harmus_core::config::TaskKind::Planning,
                Some(&session.model_id()),
            )?;
            session.set_context_window(config.context_window_for(&resolved));
            let provider = provider_for(&resolved);
            let mut hooks = AgentHooks {
                emit: Box::new(move |event: AgentEvent| {
                    let _ = event_tx.send(UiMsg::Event(event));
                }),
                external: None,
                approve: None,
            };
            run_planning_turn(&session, provider.as_ref(), &config, &goal, &mut hooks)
        })();
        let _ = tx.send(UiMsg::PlanDone(result));
    });
}

fn spawn_verify(tx: mpsc::Sender<UiMsg>, session: Arc<Session>, config: Config) {
    std::thread::spawn(move || {
        let profile = harmus_core::verify::detect(&session.root, &config.verify);
        let report = harmus_core::verify::run_verification(
            &profile,
            &session.cwd,
            &session.cancel,
            Duration::from_secs(config.verify.timeout_secs),
        );
        session.record_verification(&report);
        let _ = tx.send(UiMsg::Verification(report));
    });
}

fn spawn_compact(tx: mpsc::Sender<UiMsg>, session: Arc<Session>, config: Config) {
    std::thread::spawn(move || {
        let result = (|| -> Result<Option<harmus_core::compact::CompactionOutcome>, String> {
            let resolved = config.resolve_model(Some(&session.model_id()))?;
            session.set_context_window(config.context_window_for(&resolved));
            let provider = provider_for(&resolved);
            harmus_core::compact::compact(&session, provider.as_ref(), &config, &session.cancel)
        })();
        let _ = tx.send(UiMsg::Compacted(result));
    });
}

fn load_transcript_entries(ui: &Ui, session: &Session) {
    for message in session.messages() {
        for block in message.content {
            match block {
                harmus_core::types::ContentBlock::Text { text } => {
                    if text.trim().is_empty() {
                        continue;
                    }
                    let kind = if message.role == harmus_core::types::Role::User {
                        EntryKind::User
                    } else {
                        EntryKind::Assistant
                    };
                    ui.push(Entry::new(kind, "", text));
                }
                harmus_core::types::ContentBlock::ToolUse { name, input, .. } => {
                    let preview = harmus_core::tools::input_preview(&name, &input);
                    ui.push(Entry::new(
                        EntryKind::Tool {
                            name: name.clone(),
                            error: false,
                            done: false,
                        },
                        format!("{name} — {}", truncate_chars(&preview, 100)),
                        "",
                    ));
                }
                harmus_core::types::ContentBlock::ToolResult {
                    name,
                    content,
                    is_error,
                    ..
                } => {
                    let mut entries = ui.entries.borrow_mut();
                    if let Some(entry) = entries.iter_mut().rev().find(|e| {
                        matches!(&e.kind, EntryKind::Tool { name: n, done: false, .. } if *n == name)
                    }) {
                        entry.text = content;
                        entry.kind = EntryKind::Tool {
                            name,
                            error: is_error.unwrap_or(false),
                            done: true,
                        };
                    }
                    drop(entries);
                }
            }
        }
    }
    ui.dirty.set(true);
}

fn style_color(theme: &Theme, key: StyleKey) -> (Color, bool, bool) {
    match key {
        StyleKey::Text => (theme.foreground, false, false),
        StyleKey::Muted => (theme.muted, false, false),
        StyleKey::Accent => (theme.accent, false, false),
        StyleKey::Success => (theme.success, false, false),
        StyleKey::Code => (theme.warning, false, false),
        StyleKey::CodeBlock => (theme.foreground, false, false),
        StyleKey::Bold => (theme.foreground, true, false),
        StyleKey::Italic => (theme.foreground, false, true),
    }
}

fn styled_row<'a>(
    app: &App,
    line: &'a StyledLine,
    theme: &Theme,
    prefix: &'static str,
    prefix_color: Color,
) -> Text {
    let mut spans: Vec<Span<'a>> = Vec::new();
    if !prefix.is_empty() {
        spans.push(prefix.fg(prefix_color));
    }
    for span in &line.spans {
        let (color, bold, italic) = style_color(theme, span.style);
        let mut styled = span.text.as_str().fg(color);
        if bold {
            styled = styled.bold();
        }
        if italic {
            styled = styled.italic();
        }
        spans.push(styled);
    }
    if spans.is_empty() {
        spans.push(" ".fg(theme.foreground));
    }
    Text::new(app, spans)
}

fn replay(footer: &SplitFooter, scrollback: &Scrollback, ui: &Ui, theme: &Theme) {
    let _ = footer.reset_for_replay(true);
    let entries = ui.entries.borrow();
    let expand_all = ui.expand_all.get();
    for entry in entries.iter() {
        match &entry.kind {
            EntryKind::Assistant => {
                if entry.text.trim().is_empty() {
                    continue;
                }
                let lines = render_markdown(&entry.text);
                for (i, line) in lines.iter().enumerate() {
                    let prefix = if i == 0 { "‹ " } else { "  " };
                    let row = styled_row(scrollback.app(), line, theme, prefix, theme.foreground);
                    if write_row(footer, scrollback, &row).is_err() {
                        return;
                    }
                }
            }
            EntryKind::User => {
                for (i, line) in entry.text.split('\n').enumerate() {
                    let prefix = if i == 0 { "› " } else { "  " };
                    let row = Text::new(
                        scrollback.app(),
                        vec![prefix.fg(theme.accent), line.fg(theme.foreground)],
                    );
                    if write_row(footer, scrollback, &row).is_err() {
                        return;
                    }
                }
            }
            EntryKind::Tool { name, error, done } => {
                let mark = if *error {
                    "✗ "
                } else if *done {
                    "● "
                } else {
                    "◌ "
                };
                let color = if *error { theme.error } else { theme.accent };
                let header = Text::new(
                    scrollback.app(),
                    vec![
                        mark.fg(color),
                        name.as_str().fg(color),
                        format!("  {}", entry.label).fg(theme.muted),
                    ],
                );
                if write_row(footer, scrollback, &header).is_err() {
                    return;
                }
                if !entry.text.trim().is_empty() {
                    let expanded = entry.expanded || expand_all;
                    for line in tool_output_lines(&entry.text, expanded, COLLAPSED_LINES) {
                        let color = if *error { theme.error } else { theme.muted };
                        let row =
                            Text::new(scrollback.app(), vec!["  ".fg(theme.muted), line.fg(color)]);
                        if write_row(footer, scrollback, &row).is_err() {
                            return;
                        }
                    }
                } else if !done {
                    let row = Text::new(scrollback.app(), vec!["  running…".fg(theme.muted)]);
                    if write_row(footer, scrollback, &row).is_err() {
                        return;
                    }
                }
            }
            EntryKind::Plan => {
                for line in entry.text.lines() {
                    let row = Text::new(
                        scrollback.app(),
                        vec!["  ".fg(theme.accent), line.fg(theme.foreground)],
                    );
                    if write_row(footer, scrollback, &row).is_err() {
                        return;
                    }
                }
            }
            EntryKind::Diff => {
                for line in entry.text.lines() {
                    let color = if line.starts_with("+++") || line.starts_with("---") {
                        theme.accent
                    } else if line.starts_with('+') {
                        theme.success
                    } else if line.starts_with('-') {
                        theme.error
                    } else if line.starts_with("@@") {
                        theme.accent
                    } else {
                        theme.foreground
                    };
                    let row = Text::new(scrollback.app(), vec![line.fg(color)]);
                    if write_row(footer, scrollback, &row).is_err() {
                        return;
                    }
                }
            }
            EntryKind::Review => {
                for line in entry.text.lines() {
                    let color = if line.contains("[high]") {
                        theme.error
                    } else if line.contains("[medium]") {
                        theme.accent
                    } else if line.contains("[low]") {
                        theme.muted
                    } else {
                        theme.foreground
                    };
                    let row =
                        Text::new(scrollback.app(), vec!["  ".fg(theme.muted), line.fg(color)]);
                    if write_row(footer, scrollback, &row).is_err() {
                        return;
                    }
                }
            }
            EntryKind::Info => {
                for line in entry.text.lines() {
                    let row = Text::new(
                        scrollback.app(),
                        vec!["  ".fg(theme.muted), line.fg(theme.muted)],
                    );
                    if write_row(footer, scrollback, &row).is_err() {
                        return;
                    }
                }
            }
            EntryKind::Notice => {
                for line in entry.text.lines() {
                    let row = Text::new(
                        scrollback.app(),
                        vec!["· ".fg(theme.accent), line.fg(theme.muted)],
                    );
                    if write_row(footer, scrollback, &row).is_err() {
                        return;
                    }
                }
            }
            EntryKind::Error => {
                for line in entry.text.lines() {
                    let row = Text::new(
                        scrollback.app(),
                        vec!["✗ ".fg(theme.error), line.fg(theme.error)],
                    );
                    if write_row(footer, scrollback, &row).is_err() {
                        return;
                    }
                }
            }
            EntryKind::Verification { ok } => {
                let (mark, color) = if *ok {
                    ("✓ ", theme.success)
                } else {
                    ("✗ ", theme.error)
                };
                for line in entry.text.lines() {
                    let row = Text::new(scrollback.app(), vec![mark.fg(color), line.fg(color)]);
                    if write_row(footer, scrollback, &row).is_err() {
                        return;
                    }
                }
            }
        }
    }
}

fn write_row(footer: &SplitFooter, scrollback: &Scrollback, row: &Text) -> opentui::Result<()> {
    let snap = scrollback.snapshot(row, SnapshotOptions::default())?;
    footer.write(snap)
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let cut: String = s.chars().take(max).collect();
    format!("{cut}…")
}

fn check(cx: &mut Cx<'_>, result: opentui::Result<()>) {
    if let Err(error) = result {
        cx.fail(error);
    }
}
