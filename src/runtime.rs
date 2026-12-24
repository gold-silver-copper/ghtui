//! The message loop: terminal events and background results become [`Msg`]s;
//! [`Cmd`]s run as tokio tasks. The UI task never awaits network or git work.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::api::model::PrRef;
use crate::api::{ApiError, GitHub};
use crate::store::{ReviewState, Reviews};
use crate::ui::bars::Notice;
use anyhow::Result;
use crossterm::event::{Event, EventStream, KeyEventKind, MouseEventKind};
use futures::StreamExt;
use ratatui::DefaultTerminal;
use tokio::sync::mpsc;

use crate::data::{self, DataKey};
use crate::diff_job::{self, GitContext, JobControl, JobMsg, JobTx, RepoGit};
use crate::diff_screen::DiffOf;
use crate::review::EditPurpose;
use crate::state::{Api, Cmd, Cmds, DiffMsg, Git, Msg, Problem, State, apply_msg, timers};
use crate::view::view;
use crate::work::Failure;

struct Effects {
    gh: GitHub,
    git: GitContext,
    tx: mpsc::UnboundedSender<Msg>,
    /// The last request for each piece of data.
    fetches: HashMap<DataKey, tokio::task::JoinHandle<()>>,
    /// Running diff jobs by PR.
    jobs: HashMap<DiffOf, (Arc<JobControl>, tokio::task::JoinHandle<()>)>,
    /// Where review drafts live, or why they can't be saved.
    reviews: Result<Reviews, String>,
    /// Review saves go through one writer, in order.
    save_review: mpsc::UnboundedSender<(PrRef, ReviewState)>,
    writer: tokio::task::JoinHandle<()>,
}

pub async fn run(
    terminal: &mut DefaultTerminal,
    state: State,
    gh: GitHub,
    git: GitContext,
    reviews: Result<Reviews, String>,
    initial: Cmds,
    started: Instant,
) -> Result<()> {
    let (tx, rx) = mpsc::unbounded_channel::<Msg>();
    let (save_review, writer) = review_writer(reviews.clone(), &tx);
    let mut effects = Effects {
        gh,
        git,
        tx,
        fetches: HashMap::new(),
        jobs: HashMap::new(),
        save_review,
        writer,
        reviews,
    };
    let result = drive(terminal, state, &mut effects, rx, initial, started).await;
    // Answers cached just before quitting still reach the disk, and so do
    // drafts.
    let store = effects.gh.store().clone();
    blocking(move || store.sync()).await;
    drop(effects.save_review);
    #[expect(clippy::disallowed_methods, reason = "a file write: no progress")]
    if tokio::time::timeout(Duration::from_secs(2), effects.writer)
        .await
        .is_err()
    {
        tracing::warn!("review state was still being written at exit");
    }
    result
}

async fn drive(
    terminal: &mut DefaultTerminal,
    mut state: State,
    effects: &mut Effects,
    mut rx: mpsc::UnboundedReceiver<Msg>,
    initial: Cmds,
    started: Instant,
) -> Result<()> {
    let tx = effects.tx.clone();
    let mut events = EventStream::new();
    let mut stop = StopSignals::new()?;

    // A scripted demo (demo/tour.py) reads each frame's text to know when
    // what it waits for is on screen.
    let dump = std::env::var_os("GHTUI_FRAME_DUMP");
    draw(terminal, &state, dump.as_deref())?;
    tracing::info!(elapsed_ms = started.elapsed().as_millis(), "first paint");

    for cmd in initial {
        if effects.run(cmd).is_some() {
            tracing::warn!("an edit can't start before the first frame");
        }
    }
    check_git(tx.clone());

    loop {
        let msg = tokio::select! {
            event = events.next() => match event {
                Some(Ok(event)) => match event_msg(event) {
                    Some(msg) => msg,
                    None => continue,
                },
                Some(Err(err)) => return Err(err.into()),
                None => return Ok(()),
            },
            Some(msg) = rx.recv() => msg,
            signal = stop.recv() => {
                tracing::info!(signal, "stopping");
                save_tabs(&effects.gh, &state);
                return Ok(());
            }
        };
        let mut cmds = apply_msg(&mut state, msg);
        // Every key, scroll or resize that's ready is drawn once; each is
        // settled first, as the next may act on the page it opened. They
        // wait while the editor is to open, or ghtui to quit. The stream
        // is polled with this task's waker: crossterm wakes the waker of
        // the poll that found nothing, so one that wakes nobody would
        // leave the next key unread until something else arrives.
        let editing = |cmds: &[Cmd]| cmds.iter().any(|c| matches!(c, Cmd::Edit { .. }));
        while !state.quit
            && !editing(&cmds)
            && let std::task::Poll::Ready(event) = futures::poll!(events.next())
        {
            // Ended: the loop sees it next.
            let Some(event) = event.transpose()? else { break };
            let Some(msg) = event_msg(event) else { continue };
            cmds.extend(state.settle());
            cmds.extend(apply_msg(&mut state, msg));
        }
        // Drain whatever else is ready so a burst of results is settled
        // and drawn once.
        while let Ok(msg) = rx.try_recv() {
            cmds.extend(apply_msg(&mut state, msg));
        }
        cmds.extend(state.settle());
        cmds.extend(timers(&mut state));
        for cmd in cmds {
            // The editor needs the terminal: run here, not spawned.
            if let Some((purpose, text)) = effects.run(cmd) {
                let (stream, result) = edit_externally(terminal, events, &text).await;
                events = stream;
                let _ = tx.send(Msg::Edited(purpose, result));
            }
        }
        if state.quit {
            save_tabs(&effects.gh, &state);
            return Ok(());
        }
        draw(terminal, &state, dump.as_deref())?;
    }
}

/// What a terminal event means to ghtui, if anything.
fn event_msg(event: Event) -> Option<Msg> {
    Some(match event {
        Event::Key(key) if key.kind != KeyEventKind::Release => Msg::Key(key),
        Event::Resize(w, h) => Msg::Resize(w, h),
        Event::Paste(text) => Msg::Paste(text),
        Event::FocusGained => Msg::Focus(true),
        Event::FocusLost => Msg::Focus(false),
        Event::Mouse(m)
            if matches!(
                m.kind,
                MouseEventKind::Down(_) | MouseEventKind::ScrollDown | MouseEventKind::ScrollUp
            ) =>
        {
            Msg::Mouse(m)
        }
        _ => return None,
    })
}

/// Draws `state`, and with a `dump` path writes the frame's text there.
fn draw(
    terminal: &mut DefaultTerminal,
    state: &State,
    dump: Option<&std::ffi::OsStr>,
) -> Result<()> {
    let frame = terminal.draw(|frame| view(state, frame, crate::store::now()))?;
    if let Some(path) = dump {
        let width = usize::from(frame.buffer.area.width).max(1);
        let rows = frame.buffer.content.chunks(width);
        let text: String = rows
            .flat_map(|row| row.iter().map(ratatui::buffer::Cell::symbol).chain(["\n"]))
            .collect();
        if let Err(err) = std::fs::write(path, text) {
            tracing::warn!(%err, "couldn't write the frame dump");
        }
    }
    Ok(())
}

impl Effects {
    /// Runs `cmd` in the background. The editor needs the terminal, so an
    /// edit comes back for the loop to run.
    fn run(&mut self, cmd: Cmd) -> Option<(EditPurpose, String)> {
        let replies = panic_replies(&cmd);
        match cmd {
            Cmd::Api(api) => {
                let key = match &api {
                    Api::Fetch { key, .. } | Api::FetchMore { key, .. } => Some(key.clone()),
                    _ => None,
                };
                let older = key.as_ref().and_then(|key| self.fetches.remove(key));
                let older = older.inspect(tokio::task::JoinHandle::abort);
                let task = spawn(api, replies, older, &self.gh, &self.git, &self.tx);
                self.fetches.extend(key.map(|key| (key, task)));
            }
            Cmd::Git(git) => self.git(git, replies),
            Cmd::OpenUrl(url) => {
                spawn_guarded(&self.tx, replies, |tx| async move {
                    if let Err(err) = open_url(&url).await {
                        let text = format!("Couldn't open browser: {err}");
                        let _ = tx.send(Msg::Notice(Notice::Error(text)));
                    }
                });
            }
            // Clipboard writes go to the terminal, right away.
            Cmd::Copy(text) => copy_to_clipboard(&text),
            Cmd::Timer(timer, ms) => self.later(replies, ms, Msg::Timer(timer)),
            Cmd::SuggestLater(q) => self.later(replies, 250, Msg::SuggestDue(q)),
            Cmd::Work(work) => {
                let cx = crate::work::Cx {
                    gh: self.gh.clone(),
                    git: self.git.clone(),
                };
                spawn_guarded(&self.tx, replies, |tx| async move {
                    let done = work.run(&cx).await;
                    let _ = tx.send(Msg::Done(done));
                    told(&cx.gh, &tx);
                });
            }
            Cmd::LoadReview(pr) => self.load_review(pr, replies),
            Cmd::SaveReview(pr, review) => {
                let _ = self.save_review.send((pr, review));
            }
            Cmd::Edit { purpose, text } => return Some((purpose, text)),
        }
        None
    }

    /// Sends `msg` back in `ms` milliseconds.
    fn later(&self, replies: Vec<Msg>, ms: u64, msg: Msg) {
        spawn_guarded(&self.tx, replies, |tx| async move {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            let _ = tx.send(msg);
        });
    }

    fn git(&mut self, git: Git, replies: Vec<Msg>) {
        match git {
            Git::LoadDiff {
                of,
                job,
                base,
                range,
            } => {
                if let Some((_, handle)) = self.jobs.remove(&of) {
                    handle.abort();
                }
                let control = Arc::new(JobControl::default());
                let out = JobTx {
                    tx: self.tx.clone(),
                    of: of.clone(),
                    job,
                };
                let run = diff_job::run(self.git.clone(), base, range, out, control.clone());
                let handle = spawn_guarded(&self.tx, replies, |_| run);
                self.jobs.insert(of, (control, handle));
            }
            Git::Prioritize(of, files) => {
                if let Some((control, _)) = self.jobs.get(&of) {
                    control.prioritize(&files);
                }
            }
            Git::DetectMoves(joined) => {
                let (of, job, files) = joined.into_inner();
                let out = JobTx {
                    tx: self.tx.clone(),
                    of,
                    job,
                };
                spawn_guarded(&self.tx, replies, |_| async move {
                    let moves = blocking(move || {
                        let inputs: Vec<_> = files
                            .iter()
                            .filter_map(|(i, d)| match &d.content {
                                crate::diff::Content::Text(t) => Some((*i, &**t)),
                                _ => None,
                            })
                            .collect();
                        crate::diff::moves::detect_moves(&inputs)
                    })
                    .await;
                    out.send(JobMsg::Moves(moves));
                });
            }
            Git::SinceReview(joined) => {
                let (pr, job, old_head) = joined.into_inner();
                let Some(git) = self.job_git(&DiffOf::Pr(pr.clone())) else {
                    let result = Err(Failure::msg("the diff isn't ready"));
                    let msg = DiffMsg::Job(job, JobMsg::Since(old_head, result));
                    let _ = self.tx.send(Msg::Diff(pr.into(), msg));
                    return;
                };
                spawn_guarded(&self.tx, replies, |tx| async move {
                    let (repo, reader) = git;
                    let result =
                        diff_job::since_review_hashes(&repo, &reader, pr.number, &old_head)
                            .await
                            .map_err(Failure::from);
                    let msg = DiffMsg::Job(job, JobMsg::Since(old_head, result));
                    let _ = tx.send(Msg::Diff(pr.into(), msg));
                });
            }
            Git::ListCommits(pr) => {
                let Some(git) = self.job_git(&DiffOf::Pr(pr.clone())) else {
                    let _ = self.tx.send(Msg::Diff(
                        pr.into(),
                        DiffMsg::CommitsListed(Err(Failure::msg("the diff isn't ready"))),
                    ));
                    return;
                };
                spawn_guarded(&self.tx, replies, |tx| async move {
                    let (repo, _) = git;
                    let result = async {
                        let head = repo
                            .rev_parse(&format!("refs/ghtui/pr/{}/head", pr.number))
                            .await?;
                        let base = format!("refs/ghtui/pr/{}/base", pr.number);
                        let merge_base = repo.merge_base(&base, &head).await?;
                        repo.commits(&merge_base, &head).await
                    }
                    .await
                    .map_err(Failure::from);
                    let _ = tx.send(Msg::Diff(pr.into(), DiffMsg::CommitsListed(result)));
                });
            }
            Git::MapOutdated(joined) => {
                let (pr, job, head, threads) = joined.into_inner();
                let Some(git) = self.job_git(&DiffOf::Pr(pr.clone())) else { return };
                spawn_guarded(&self.tx, replies, |tx| async move {
                    let (repo, reader) = git;
                    let mapped = diff_job::map_outdated(&repo, &reader, &head, &threads).await;
                    let msg = DiffMsg::Job(job, JobMsg::Mapped(mapped));
                    let _ = tx.send(Msg::Diff(pr.into(), msg));
                });
            }
        }
    }

    fn load_review(&self, pr: PrRef, replies: Vec<Msg>) {
        let reviews = self.reviews.clone();
        spawn_guarded(&self.tx, replies, |tx| async move {
            let review = match reviews {
                Ok(reviews) => {
                    let key = (pr.repo.owner.clone(), pr.repo.name.clone(), pr.number);
                    blocking(move || reviews.get(&key.0, &key.1, key.2))
                        .await
                        .map_err(Failure::from)
                }
                Err(err) => Err(Failure::msg(err)),
            };
            let _ = tx.send(Msg::Diff(pr.into(), DiffMsg::ReviewLoaded(review)));
        });
    }

    fn job_git(&self, of: &DiffOf) -> Option<RepoGit> {
        self.jobs.get(of).and_then(|(control, _)| control.git())
    }
}

/// Runs a GitHub request and sends its answer, then the rate limits (and
/// the token's state, when it changed), once `older`, a stopped request
/// for the same data, has ended.
fn spawn(
    api: Api,
    replies: Vec<Msg>,
    older: Option<tokio::task::JoinHandle<()>>,
    gh: &GitHub,
    git: &GitContext,
    tx: &mpsc::UnboundedSender<Msg>,
) -> tokio::task::JoinHandle<()> {
    let (gh, git) = (gh.clone(), git.clone());
    spawn_guarded(tx, replies, |tx| async move {
        // All it sent is on its way before anything is asked again.
        if let Some(older) = older {
            let _ = older.await;
        }
        let msg = match api {
            Api::FetchViewer => Msg::Viewer(gh.viewer_login().await),
            Api::Fetch { key, cached } => {
                // Nothing on screen yet: the cache's copy first.
                let send_cached = |gh: GitHub, key: DataKey| async {
                    let lookup = key.clone();
                    if let Some(c) = blocking(move || data::load::cached(&gh, &lookup)).await {
                        let _ = tx.send(Msg::fetched_at(key, Ok(c.value), Some(c.fetched_at)));
                    }
                };
                if cached && key.cache_first() {
                    send_cached(gh.clone(), key.clone()).await;
                }
                // A first look before the rest only for a page showing
                // nothing yet: one showing it already would be built
                // twice, the first time with less.
                let early = cached.then_some(&tx);
                let result = data::load::load(&gh, &git, &key, None, early).await;
                Msg::Fetched {
                    key,
                    result,
                    cached_at: None,
                }
            }
            Api::FetchMore { key, after } => {
                let more = Some(after.clone());
                let result = data::load::load(&gh, &git, &key, more, None).await;
                Msg::FetchedMore(key, after, result)
            }
            Api::SaveVisits(visits) => {
                gh.remember(crate::store::VISITS, &visits);
                return;
            }
            Api::FetchViewed(pr) => {
                let result = gh.viewed_files(&pr).await;
                Msg::Diff(pr.into(), DiffMsg::ViewedLoaded(Box::new(result)))
            }
            Api::FetchThreads(pr) => {
                let result = gh.review_threads(&pr).await;
                Msg::Diff(pr.into(), DiffMsg::ThreadsLoaded(result))
            }
            Api::FetchPatches(pr) => {
                let result = gh.pr_patches(&pr).await;
                Msg::Diff(pr.into(), DiffMsg::PatchesLoaded(result))
            }
            Api::FetchPendingReview(pr) => {
                let result = gh.pending_review(&pr).await;
                let comments = result.map(|(_, pending)| pending.map_or(0, |p| p.comments));
                Msg::Diff(pr.into(), DiffMsg::PendingReview(comments))
            }
            Api::FetchLastReview { pr, login } => {
                let result = gh.last_review_commit(&pr, &login).await;
                Msg::Diff(pr.into(), DiffMsg::LastReview(result))
            }
        };
        let _ = tx.send(msg);
        told(&gh, &tx);
    })
}

/// After a request: the rate limits, and what GitHub's answers left out,
/// doubted or rejected.
fn told(gh: &GitHub, tx: &mpsc::UnboundedSender<Msg>) {
    let _ = tx.send(Msg::RateLimits(gh.rate_limits()));
    let left_out = gh.take_left_out();
    if !left_out.is_empty() {
        let text = format!("GitHub left some data out: {}", left_out.join("; "));
        let _ = tx.send(Msg::Notice(Notice::Error(text)));
    }
    let doubts = gh.take_doubts();
    if !doubts.is_empty() {
        let text = format!("GitHub's answer doesn't add up: {}", doubts.join("; "));
        let _ = tx.send(Msg::Notice(Notice::Error(text)));
    }
    if let Some(rejected) = gh.token_rejected_change() {
        let hint = crate::api::auth::sign_in_hint(crate::host::current());
        let text = format!("GitHub rejected the token: {hint}, then restart");
        let _ = tx.send(Msg::Problem(Problem::Auth, rejected.then_some(text)));
    }
}

/// Spawns the task `start` makes from a sender of its own. If it panics,
/// the panic is logged and reported, and `replies` (what it would have
/// answered, as errors) go out instead, so no screen waits forever.
fn spawn_guarded<F: Future<Output = ()> + Send + 'static>(
    tx: &mpsc::UnboundedSender<Msg>,
    replies: Vec<Msg>,
    start: impl FnOnce(mpsc::UnboundedSender<Msg>) -> F,
) -> tokio::task::JoinHandle<()> {
    use futures::FutureExt;
    let task = start(tx.clone());
    let tx = tx.clone();
    tokio::spawn(async move {
        if let Err(panic) = std::panic::AssertUnwindSafe(task).catch_unwind().await {
            let what = panic_message(&*panic);
            tracing::error!(what, "background task panicked");
            let _ = tx.send(Msg::Notice(Notice::Error(format!(
                "Internal error: {what} (this is a bug; details are in the log)"
            ))));
            for reply in replies {
                let _ = tx.send(reply);
            }
        }
    })
}

/// Runs `f` on the blocking pool. A panic in `f` resumes in the caller, so
/// [`spawn_guarded`] reports it.
pub(crate) async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    match tokio::task::spawn_blocking(f).await {
        Ok(value) => value,
        Err(err) => match err.try_into_panic() {
            Ok(panic) => std::panic::resume_unwind(panic),
            // Only at runtime shutdown.
            Err(err) => std::panic::resume_unwind(Box::new(err.to_string())),
        },
    }
}

fn panic_message(panic: &(dyn std::any::Any + Send)) -> String {
    panic
        .downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".into())
}

/// The replies `cmd` owes the UI, as failures: sent if its task panics.
fn panic_replies(cmd: &Cmd) -> Vec<Msg> {
    fn api<T>() -> Result<T, ApiError> {
        Err(ApiError::Internal("ghtui hit a bug".into()))
    }
    fn git<T>() -> Result<T, Failure> {
        Err(Failure::msg("ghtui hit a bug"))
    }
    fn diff(pr: &PrRef, msg: DiffMsg) -> Msg {
        Msg::Diff(pr.clone().into(), msg)
    }
    let msg = match cmd {
        Cmd::Api(Api::FetchViewer) => Msg::Viewer(api()),
        Cmd::Api(Api::Fetch { key, .. }) => Msg::fetched(key.clone(), api()),
        Cmd::Api(Api::FetchMore { key, after }) => {
            Msg::FetchedMore(key.clone(), after.clone(), api())
        }
        Cmd::Api(Api::FetchViewed(pr)) => diff(pr, DiffMsg::ViewedLoaded(Box::new(api()))),
        Cmd::Api(Api::FetchThreads(pr)) => diff(pr, DiffMsg::ThreadsLoaded(api())),
        Cmd::Api(Api::FetchPatches(pr)) => diff(pr, DiffMsg::PatchesLoaded(api())),
        Cmd::Git(Git::MapOutdated(joined)) => {
            let (pr, job, _, threads) = joined.get();
            let none = threads.iter().map(|t| (t.thread.clone(), None)).collect();
            diff(pr, DiffMsg::Job(*job, JobMsg::Mapped(none)))
        }
        Cmd::LoadReview(pr) => diff(pr, DiffMsg::ReviewLoaded(git())),
        Cmd::Work(work) => Msg::Done(work.failed()),
        Cmd::Api(Api::FetchPendingReview(pr)) => diff(pr, DiffMsg::PendingReview(api())),
        Cmd::Api(Api::FetchLastReview { pr, .. }) => diff(pr, DiffMsg::LastReview(api())),
        Cmd::Git(Git::LoadDiff { of, job, .. }) => Msg::Diff(
            of.clone(),
            DiffMsg::Job(*job, JobMsg::Failed(Failure::msg("ghtui hit a bug"))),
        ),
        Cmd::Git(Git::DetectMoves(joined)) => {
            let (of, job, _) = joined.get();
            Msg::Diff(of.clone(), DiffMsg::Job(*job, JobMsg::Moves(Vec::new())))
        }
        Cmd::Git(Git::SinceReview(joined)) => {
            let (pr, job, old) = joined.get();
            diff(pr, DiffMsg::Job(*job, JobMsg::Since(old.clone(), git())))
        }
        Cmd::Git(Git::ListCommits(pr)) => diff(pr, DiffMsg::CommitsListed(git())),
        // Nothing waits on these.
        Cmd::OpenUrl(_)
        | Cmd::Copy(_)
        | Cmd::Timer(..)
        | Cmd::SuggestLater(_)
        | Cmd::Api(Api::SaveVisits(_))
        | Cmd::Git(Git::Prioritize(..))
        | Cmd::SaveReview(..)
        | Cmd::Edit { .. } => return Vec::new(),
    };
    vec![msg]
}

/// Writes review state in the order it was saved (only the latest per PR
/// when several are waiting), and reports when drafts stop or resume
/// reaching the disk.
fn review_writer(
    reviews: Result<Reviews, String>,
    tx: &mpsc::UnboundedSender<Msg>,
) -> (
    mpsc::UnboundedSender<(PrRef, ReviewState)>,
    tokio::task::JoinHandle<()>,
) {
    let (save, mut saves) = mpsc::unbounded_channel::<(PrRef, ReviewState)>();
    let gone = Msg::Problem(
        Problem::Drafts,
        Some("Drafts are no longer being saved (internal error; see the log)".into()),
    );
    let writer = spawn_guarded(tx, vec![gone], |out| async move {
        let mut failing = false;
        while let Some(first) = saves.recv().await {
            let mut latest: Vec<(PrRef, ReviewState)> = vec![first];
            while let Ok((pr, review)) = saves.try_recv() {
                match latest.iter_mut().find(|(p, _)| *p == pr) {
                    Some(slot) => slot.1 = review,
                    None => latest.push((pr, review)),
                }
            }
            let result = match reviews.clone() {
                Ok(reviews) => blocking(move || {
                    latest.iter().try_for_each(|(pr, review)| {
                        reviews.put(&pr.repo.owner, &pr.repo.name, pr.number, review)
                    })
                })
                .await
                .map_err(|e| e.to_string()),
                Err(err) => Err(err),
            };
            match result {
                Ok(()) if failing => {
                    failing = false;
                    let _ = out.send(Msg::Problem(Problem::Drafts, None));
                }
                Ok(()) => {}
                Err(err) => {
                    tracing::warn!(%err, "saving review state failed");
                    failing = true;
                    let text = format!("Drafts are not being saved: {err}");
                    let _ = out.send(Msg::Problem(Problem::Drafts, Some(text)));
                }
            }
        }
    });
    (save, writer)
}

/// The signals that ask ghtui to stop: quitting on them restores the
/// terminal (a plain `kill` would leave it in raw mode with mouse
/// reporting on).
struct StopSignals {
    #[cfg(unix)]
    signals: Vec<(&'static str, tokio::signal::unix::Signal)>,
}

impl StopSignals {
    fn new() -> std::io::Result<Self> {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            Ok(Self {
                signals: vec![
                    ("SIGTERM", signal(SignalKind::terminate())?),
                    ("SIGHUP", signal(SignalKind::hangup())?),
                    ("SIGQUIT", signal(SignalKind::quit())?),
                ],
            })
        }
        #[cfg(not(unix))]
        Ok(Self {})
    }

    /// The name of the next stop signal to arrive.
    async fn recv(&mut self) -> &'static str {
        #[cfg(unix)]
        {
            let waits = self.signals.iter_mut().map(|(name, signal)| {
                Box::pin(async move {
                    signal.recv().await;
                    *name
                })
            });
            futures::future::select_all(waits).await.0
        }
        #[cfg(not(unix))]
        std::future::pending().await
    }
}

/// Remembers the open tabs for next time. One tab isn't remembered:
/// ghtui starts at home, as it always has.
fn save_tabs(gh: &GitHub, state: &State) {
    let urls = if state.tab_count() > 1 {
        state.tab_urls()
    } else {
        Vec::new()
    };
    gh.remember(crate::store::TABS, &urls);
}

/// Puts `text` on the clipboard with OSC 52 (through tmux too, when its
/// `set-clipboard` allows).
fn copy_to_clipboard(text: &str) {
    use base64::Engine;
    use std::io::Write;
    let encoded = base64::engine::general_purpose::STANDARD.encode(text);
    let sequence = if std::env::var_os("TMUX").is_some() {
        format!("\x1bPtmux;\x1b\x1b]52;c;{encoded}\x07\x1b\\")
    } else {
        format!("\x1b]52;c;{encoded}\x07")
    };
    let mut out = std::io::stdout();
    let _ = out.write_all(sequence.as_bytes());
    let _ = out.flush();
}

/// Opens a web or email link in the default handler. Nothing else is
/// opened, whatever the link came from.
async fn open_url(url: &str) -> std::io::Result<()> {
    if crate::ui::markdown::scheme(url)
        .is_none_or(|s| !matches!(s.as_str(), "http" | "https" | "mailto"))
    {
        return Err(std::io::Error::other("only web and email links are opened"));
    }
    // Never through a shell: `cmd /C start` would run `&` in a URL.
    let (program, args): (&str, Vec<&str>) = if cfg!(target_os = "macos") {
        ("open", vec![url])
    } else if cfg!(windows) {
        ("rundll32", vec!["url.dll,FileProtocolHandler", url])
    } else {
        ("xdg-open", vec![url])
    };
    let status = tokio::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await?;
    if status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(format!(
            "{program} exited with {status}"
        )))
    }
}

/// Diffs need a recent git. Check in the background and
/// warn instead of blocking startup.
fn check_git(tx: mpsc::UnboundedSender<Msg>) {
    tokio::spawn(async move {
        let problem = match crate::git::version().await {
            Ok(v) if v >= crate::git::MIN_VERSION => {
                tracing::info!(version = %v, "git");
                return;
            }
            Ok(v) => format!(
                "git {v} is too old; ghtui needs {} or newer",
                crate::git::MIN_VERSION
            ),
            Err(err) => format!("git not available: {err}"),
        };
        tracing::warn!("{problem}");
        let _ = tx.send(Msg::Notice(Notice::Error(problem)));
    });
}

/// A temporary file holding `text` for the editor: created exclusively
/// (never through a symlink someone planted), readable only by you, and
/// removed when dropped.
fn draft_file(text: &str) -> std::io::Result<tempfile::NamedTempFile> {
    let mut file = tempfile::Builder::new()
        .prefix("ghtui-")
        .suffix(".md")
        .tempfile()?;
    std::io::Write::write_all(&mut file, text.as_bytes())?;
    Ok(file)
}

/// Clears the screen and has the next frame drawn whole. Not
/// [`ratatui::Terminal::clear`]: it asks the terminal where its cursor is
/// first, which right after an editor (input not yet read again) can time
/// out, leaving the screen blank but for what changes.
fn redraw_whole(terminal: &mut DefaultTerminal) -> std::io::Result<()> {
    use ratatui::backend::Backend;
    terminal.backend_mut().clear()?;
    // Each swap blanks the buffer it leaves behind: twice, both are.
    terminal.swap_buffers();
    terminal.swap_buffers();
    Ok(())
}

/// Suspends the TUI and edits `text` in `$VISUAL`/`$EDITOR` (default `vi`).
/// Terminal input is released for the editor and taken back after.
async fn edit_externally(
    terminal: &mut DefaultTerminal,
    events: EventStream,
    text: &str,
) -> (EventStream, Result<String, Failure>) {
    use crossterm::ExecutableCommand;
    // Stop reading keys so the editor gets them.
    drop(events);
    let result = async {
        let file = draft_file(text)?;
        let path = file.path().to_owned();
        crate::restore_terminal();
        let editor = std::env::var("VISUAL")
            .or_else(|_| std::env::var("EDITOR"))
            .unwrap_or_else(|_| "vi".into());
        // Through the shell, so EDITOR may carry arguments ("code --wait").
        let status = tokio::process::Command::new("sh")
            .arg("-c")
            .arg(format!("{editor} \"$1\""))
            .arg("sh")
            .arg(&path)
            .status()
            .await;
        let restored = crossterm::terminal::enable_raw_mode()
            .and_then(|()| {
                std::io::stdout()
                    .execute(crossterm::terminal::EnterAlternateScreen)
                    .map(drop)
            })
            .and_then(|()| redraw_whole(terminal));
        crate::capture_input(true);
        if let Err(err) = restored {
            tracing::error!(%err, "couldn't restore the terminal after the editor");
        }
        match status {
            // By path: editors may replace the file rather than write it.
            Ok(status) if status.success() => Ok(std::fs::read_to_string(&path)?),
            Ok(status) => Err(Failure::msg(format!("{editor} exited with {status}"))),
            Err(err) => Err(Failure::msg(format!("couldn't start {editor}: {err}"))),
        }
    }
    .await;
    (EventStream::new(), result)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A panicking task still answers: a notice, then the failure reply
    /// the screen is waiting for.
    #[tokio::test]
    async fn panicking_task_sends_its_replies() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let pr = PrRef::parse("o/r#1").unwrap();
        let cmd = Cmd::Api(Api::FetchThreads(pr.clone()));
        let handle = spawn_guarded(&tx, panic_replies(&cmd), |_| async { panic!("boom") });
        handle.await.unwrap();
        assert!(matches!(
            rx.recv().await,
            Some(Msg::Notice(Notice::Error(e))) if e.contains("boom")
        ));
        assert!(matches!(
            rx.recv().await,
            Some(Msg::Diff(p, DiffMsg::ThreadsLoaded(Err(ApiError::Internal(_))))) if p == DiffOf::Pr(pr.clone())
        ));
    }

    /// What runs commands, against a local GitHub at `base`.
    fn effects(base: &str) -> (Effects, mpsc::UnboundedReceiver<Msg>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let reviews = Err("not here".to_owned());
        let (save_review, writer) = review_writer(reviews.clone(), &tx);
        let token = crate::api::auth::Token::new("t");
        let effects = Effects {
            gh: GitHub::with_base_uri(token, crate::store::Store::disabled(), base),
            git: GitContext {
                cache_root: "none".into(),
                credentials: crate::git::credentials::Credentials::Ambient,
                cwd: "none".into(),
            },
            tx,
            fetches: HashMap::new(),
            jobs: HashMap::new(),
            reviews,
            save_review,
            writer,
        };
        (effects, rx)
    }

    /// A pull request comes twice from one fetch, and a list's next page
    /// apart from it: once a refresh is asked for, neither lands on its
    /// answer, however late GitHub sends it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_refresh_ends_the_requests_before_it() {
        use crate::common::{PR_RESPONSE, Reply, answer_on};
        use crate::data::Data;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::sync::Semaphore;

        let threads = |id: usize| {
            serde_json::json!([{
                "id": id.to_string(), "unread": true, "reason": "mention",
                "updated_at": "2026-10-03T12:00:00Z", "repository": {"full_name": "o/r"},
                "subject": {"title": "T", "type": "PullRequest"}
            }])
        };
        let pr = PrRef::parse("o/r#7").unwrap();
        for key in [
            DataKey::Pr(pr.clone()),
            DataKey::Notifications(String::new()),
        ] {
            // The old request's end waits: `asked` once it's here, and
            // answered once `late` has a permit.
            let (asked, late) = (Arc::new(Semaphore::new(0)), Arc::new(Semaphore::new(0)));
            let (here, wait) = (asked.clone(), late.clone());
            let fetches = AtomicUsize::new(0);
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = answer_on(listener, move |request| {
                let behind = request.body.contains("behindBy");
                if behind || request.request_line.contains("page=2") {
                    here.add_permits(1);
                    tokio::task::block_in_place(|| {
                        let waited = tokio::runtime::Handle::current().block_on(wait.acquire());
                        waited.unwrap().forget();
                    });
                    return if behind {
                        let count = r#"{"data":{"repository":{"ref":{"compare":{"behindBy":3}}}}}"#;
                        Reply::new(200, count)
                    } else {
                        Reply::new(200, threads(100).to_string())
                    };
                }
                let n = fetches.fetch_add(1, Ordering::SeqCst);
                if request.request_line.starts_with("POST") {
                    let state = if n == 0 { "OPEN" } else { "CLOSED" };
                    let pr = PR_RESPONSE
                        .replace(r#""state": "OPEN""#, &format!(r#""state": "{state}""#));
                    return Reply::new(200, pr);
                }
                let link = r#"<https://api.github.com/notifications?page=2>; rel="next""#;
                Reply::new(200, threads(n).to_string()).header("link", link)
            });
            let (mut effects, mut rx) = effects(&base);
            let mut state = crate::state::tests::state();
            let more = |state: &mut State| {
                let after = state
                    .data
                    .get_mut(&key)
                    .and_then(crate::state::Remote::ask_more);
                Cmd::Api(Api::FetchMore {
                    key: key.clone(),
                    after: after.unwrap(),
                })
            };

            // Fetched, and the old request for more of it is on its way.
            state
                .ensure(key.clone(), false)
                .into_iter()
                .for_each(|cmd| {
                    effects.run(cmd);
                });
            while state.get(&key).is_none() || state.data[&key].loading {
                let _ = apply_msg(&mut state, rx.recv().await.unwrap());
            }
            let is_list = matches!(key, DataKey::Notifications(_));
            if is_list {
                effects.run(more(&mut state));
            }
            asked.acquire().await.unwrap().forget();

            // Refreshed, and the list's next page wanted again.
            state.ensure(key.clone(), true).into_iter().for_each(|cmd| {
                effects.run(cmd);
            });
            while state.data[&key].loading {
                let _ = apply_msg(&mut state, rx.recv().await.unwrap());
            }
            if is_list {
                let _ = more(&mut state);
            }

            // The old request's answer: all that's sent is read.
            late.add_permits(1);
            drop(effects);
            while let Some(msg) = rx.recv().await {
                let _ = apply_msg(&mut state, msg);
            }
            match state.get(&key) {
                Some(Data::Pr(d)) => assert_eq!(d.state, crate::api::browse::PrState::Closed),
                Some(Data::Notifications(inbox)) => {
                    let ids: Vec<&str> = inbox.list.items.iter().map(|n| &*n.id).collect();
                    assert_eq!(ids, ["1"]);
                }
                other => panic!("{other:?}"),
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn drafts_for_the_editor_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let a = draft_file("secret").unwrap();
        let b = draft_file("secret").unwrap();
        assert_ne!(a.path(), b.path());
        let mode = std::fs::metadata(a.path()).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "{mode:o}");
        assert_eq!(std::fs::read_to_string(a.path()).unwrap(), "secret");
    }

    #[tokio::test]
    async fn only_web_and_email_links_open() {
        for url in [
            "file:///etc/passwd",
            "vscode://x",
            "ghtui:star",
            "/relative",
        ] {
            let err = open_url(url).await.unwrap_err();
            assert!(err.to_string().contains("only web"), "{url}");
        }
    }

    #[tokio::test]
    async fn panics_on_the_blocking_pool_reach_the_guard() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let handle = spawn_guarded(&tx, Vec::new(), |_| async {
            blocking(|| panic!("deep")).await;
        });
        handle.await.unwrap();
        assert!(matches!(
            rx.recv().await,
            Some(Msg::Notice(Notice::Error(e))) if e.contains("deep")
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_failed_refresh_keeps_the_pr_already_shown_in_the_cache() {
        use crate::common::{PR_RESPONSE, Reply, answer_on};
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::sync::Semaphore;

        let first = AtomicBool::new(true);
        let late = Arc::new(Semaphore::new(0));
        let wait = late.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = answer_on(listener, move |request| {
            if request.body.contains("behindBy") {
                tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current()
                        .block_on(wait.acquire())
                        .unwrap()
                        .forget();
                });
                return Reply::new(400, "");
            }
            if first.swap(false, Ordering::SeqCst) {
                Reply::new(200, PR_RESPONSE)
            } else {
                Reply::new(400, "")
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let (mut effects, mut rx) = effects(&base);
        let gh = GitHub::with_base_uri(
            crate::api::auth::Token::new("t"),
            crate::store::Store::open(&dir.path().join("cache.redb")),
            &base,
        );
        effects.gh = gh.clone();
        let key = DataKey::Pr(PrRef::parse("o/r#7").unwrap());
        let mut state = crate::state::tests::state();
        for refresh in [false, true] {
            for cmd in state.ensure(key.clone(), refresh) {
                let _ = effects.run(cmd);
            }
            while state.data[&key].loading {
                let _ = apply_msg(&mut state, rx.recv().await.unwrap());
            }
            assert!(state.get(&key).is_some());
            assert_eq!(state.data[&key].error.is_some(), refresh);
        }
        late.add_permits(1);
        drop(effects);
        while rx.recv().await.is_some() {}
        assert!(data::load::cached(&gh, &key).is_some());
    }
}
