//! Changing GitHub from a page: merging, closing and reopening, marking a
//! draft ready, updating a branch, approving, re-running and cancelling
//! runs, marking notifications read or done. What an action does where
//! you are is decided once, by [`plan`]: the key, the menu and the command
//! palette all ask it, so they can't disagree, and it asks GitHub's own
//! word on what you may do. Every change goes to GitHub as a [`Change`]
//! ([`Changing`]) and its answer is handled by [`on_changed`]; the page
//! then follows GitHub until it shows the change ([`Shows`]).

use crate::api::ApiError;
use crate::api::browse::{CheckOutcome, IssueDetail, IssueState, Job, PrState, WorkflowRun};
use crate::api::change::{Change, CloseReason, MergeMethod};
use crate::api::model::{
    ChecksState, MergeState, PrDetail, PrRef, Readiness, RepoId, ReviewDecision,
};
use crate::api::notifications::Inbox;
use crate::route::{Route, discussions, issues, pulls, runs, search, security};

use crate::data::{DataKey, Picked};
use crate::forms::{About, Answer, Ask};
use crate::keymap::Action;
use crate::nav;
use crate::state::{Api, Cmd, Cmds, Overlay, Screen, State};
use crate::work::{self, Cx, Failure};

mod inbox;
mod merge;

/// The actions that change GitHub, as the menu lists them.
pub const ACTIONS: [Action; 10] = [
    Action::MarkRead,
    Action::MarkDone,
    Action::MarkAllRead,
    Action::MarkAllDone,
    Action::Merge,
    Action::Approve,
    Action::ReadyForReview,
    Action::UpdateBranch,
    Action::Rerun,
    Action::Close,
];

/// Why an issue, a pull request or a discussion can't be closed, or
/// reopened, when GitHub says so.
pub(crate) const CANT_CLOSE: &str =
    "GitHub doesn't let you close it: that takes its author or triage access";
pub(crate) const CANT_REOPEN: &str = "GitHub doesn't let you reopen it";

/// A question before an action's change ([`Ask`]): what it is, what's
/// worth knowing first, and the ways to make it.
pub fn confirm(
    action: Action,
    about: Subject,
    title: String,
    facts: Vec<(String, bool)>,
    choices: Vec<(String, Change)>,
) -> Ask {
    Ask::new(About::Act(action, about), title, facts, answers(choices))
}

/// Asking first about the one way to make a change.
pub fn ask_one(
    action: Action,
    about: Subject,
    title: String,
    facts: Vec<(String, bool)>,
    label: &str,
    change: Change,
) -> Step {
    let choices = vec![(label.to_owned(), change)];
    Step::Ask(Box::new(confirm(action, about, title, facts, choices)))
}

/// Ways to make a change, as a question's answers.
fn answers(choices: Vec<(String, Change)>) -> Vec<(String, Answer)> {
    (choices.into_iter())
        .map(|(label, change)| (label, Answer::Change(change)))
        .collect()
}

/// What sent a change: GitHub's answer goes back there, and only there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum By {
    /// A confirmation, about this.
    Confirm(Subject),
    /// An action that asks nothing first, about this.
    Act(Subject),
    /// The composer, posting a comment.
    Compose,
    /// The composer, replying to one of this pull request's threads.
    Reply(PrRef),
    Star,
    /// An edit to what's on GitHub (from the composer or a picker), about
    /// this.
    Edit(Subject),
}

/// An action asked for on something not loaded yet (a list's row, a
/// pull request to check out): it runs once that's in, if you're still
/// on the page.
#[derive(Debug, Clone)]
pub struct Pending {
    action: Action,
    subject: Subject,
    route: Option<Route>,
    then: fn(&mut State, Subject, Action) -> Cmds,
}

/// What an action does here.
#[derive(Debug)]
pub(crate) enum Plan {
    /// Ask first: what, what's worth knowing (each with whether it's a
    /// problem), and the ways to make it.
    Ask(String, Vec<(String, bool)>, Vec<(String, Change)>),
    Do(Change),
    Approve(PrRef),
    /// It's about something that has to load first.
    Load,
    /// Choose why to dismiss a security alert.
    Dismiss(crate::security::Dismissing),
}

/// What an action on what's on screen does, once its feature has planned
/// it, or a picker's row: what [`take`] goes ahead with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Close the picker without taking any further action.
    Cancel,
    /// Say what's being done, and send it.
    Send(Change, Subject),
    /// Ask first.
    Ask(Box<Ask>),
    /// Choose in a picker.
    Pick(crate::picker::Kind),
    /// Write it in the composer, starting with this text.
    Compose(crate::compose::Target, String),
    /// Say what's being done, and start the job.
    Start(String, work::Work),
    /// Set a form's row to this ([`crate::forms::fill`]).
    Fill(Route, crate::ui::form::Row, String),
}

/// Goes ahead with a planned step, or says why it can't.
pub fn take(state: &mut State, planned: Result<Step, String>) -> Cmds {
    match planned {
        Ok(Step::Cancel) => Cmds::new(),
        Err(why) => state.just_say(why),
        Ok(Step::Send(change, about)) => {
            state.info(format!("{}…", doing(&change)));
            send(change, By::Act(about)).into()
        }
        Ok(Step::Ask(ask)) => {
            state.overlay = Some(Overlay::Ask(ask));
            Cmds::new()
        }
        Ok(Step::Pick(kind)) => state.open_picker(kind),
        Ok(Step::Compose(target, text)) => state.compose(target, &text),
        Ok(Step::Start(doing, job)) => {
            state.info(doing);
            work::start(job)
        }
        Ok(Step::Fill(route, row, value)) => crate::forms::fill(state, &route, &row, value),
    }
}

/// Runs one of [`ACTIONS`] on what's on screen, or on the selected row
/// of a list.
pub fn act(state: &mut State, action: Action) -> Cmds {
    let Some(subject) = subject(state, action) else {
        return state.just_say(elsewhere(action));
    };
    // A row's may be an old copy (from the cache, before a change); a
    // page keeps its own fresh.
    let row = state.route().is_some_and(|r| Subject::of(r).is_none());
    let fresh = if row {
        state.ensure(subject.need(), false)
    } else {
        Cmds::new()
    };
    fresh.and(act_on(state, subject, action))
}

fn act_on(state: &mut State, subject: Subject, action: Action) -> Cmds {
    let step = match plan_here(state, &subject, action) {
        Err(why) => Err(why),
        Ok(Plan::Ask(title, facts, choices)) => Ok(Step::Ask(Box::new(confirm(
            action, subject, title, facts, choices,
        )))),
        Ok(Plan::Do(change)) => Ok(Step::Send(change, subject)),
        Ok(Plan::Dismiss(d)) => Ok(Step::Pick(crate::picker::Kind::Alert(d))),
        Ok(Plan::Approve(pr)) => return crate::review::open_approve(state, pr),
        Ok(Plan::Load) => return wait(state, action, subject, act_on),
    };
    take(state, step)
}

/// Loads what `action` is about, then does it (`then`), if you're still
/// on the page: with what's loaded, or saying why it couldn't be.
pub fn wait(
    state: &mut State,
    action: Action,
    subject: Subject,
    then: fn(&mut State, Subject, Action) -> Cmds,
) -> Cmds {
    state.info(format!("Loading {}…", subject.name()));
    let need = subject.need();
    state.pending = Some(Pending {
        action,
        subject,
        route: state.route().cloned(),
        then,
    });
    state.ensure(need, false)
}

/// What an action changes: a pull request, an issue, a run, a job, a
/// notification's thread or what the inbox shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Subject {
    Pr(PrRef),
    Issue(RepoId, u64),
    Run(RepoId, u64, Option<u64>),
    /// A job, with its run when its page has it.
    Job(RepoId, Option<u64>, u64),
    /// A thread, by its ID, in the inbox `query` lists.
    Thread {
        id: String,
        query: String,
    },
    /// What the inbox `query` lists shows.
    Inbox {
        query: String,
    },
    /// A security alert.
    Alert(crate::api::security::AlertRef),
    /// A discussion and its comments.
    Discussion(crate::api::browse::DiscussionsOf, u64),
}

impl Subject {
    /// What's on screen: a page about one thing, or a pull request's
    /// files.
    pub(crate) fn on_screen(state: &State) -> Option<Self> {
        match state.screen() {
            Screen::Diff(d) => d.of.pr().cloned().map(Subject::Pr),
            Screen::Page(p) => Subject::of(&p.route),
        }
    }

    /// The subject of a page about one thing.
    fn of(route: &Route) -> Option<Self> {
        Some(match route {
            Route::Pulls(pulls::Pr { pr, .. }) => Subject::Pr(pr.clone()),
            Route::Issues(issues::Issue { repo, number }) => Subject::Issue(repo.clone(), *number),
            Route::Runs(runs::WorkflowRun { repo, run, attempt }) => {
                Subject::Run(repo.clone(), *run, *attempt)
            }
            Route::Runs(runs::Job { repo, run, job, .. }) => Subject::Job(repo.clone(), *run, *job),
            Route::Security(security::Alert { repo, kind, number }) => {
                Subject::Alert(crate::api::security::AlertRef {
                    repo: repo.clone(),
                    kind: *kind,
                    number: *number,
                })
            }
            Route::Discussions(discussions::Discussion { of, number }) => {
                Subject::Discussion(of.clone(), *number)
            }
            _ => return None,
        })
    }

    /// What planning for it reads.
    fn need(&self) -> DataKey {
        match self {
            Subject::Pr(pr) => DataKey::Pr(pr.clone()),
            Subject::Issue(repo, number) => DataKey::Issue(repo.clone(), *number),
            Subject::Run(repo, run, attempt) => DataKey::Run(repo.clone(), *run, *attempt),
            Subject::Job(repo, _, job) => DataKey::Job(repo.clone(), *job),
            Subject::Thread { query, .. } | Subject::Inbox { query } => {
                DataKey::Notifications(query.clone())
            }
            Subject::Alert(a) => DataKey::Alert(a.clone()),
            Subject::Discussion(of, number) => DataKey::Discussion(of.clone(), *number),
        }
    }

    /// Whether `action` is for it: the one place that says so.
    fn fits(&self, action: Action) -> bool {
        use Action as A;
        match self {
            Subject::Pr(_) => matches!(
                action,
                A::Merge | A::Approve | A::ReadyForReview | A::UpdateBranch | A::Close
            ),
            Subject::Issue(..) | Subject::Alert(_) | Subject::Discussion(..) => action == A::Close,
            Subject::Run(..) | Subject::Job(..) => matches!(action, A::Rerun | A::Close),
            Subject::Thread { .. } => matches!(action, A::MarkRead | A::MarkDone),
            Subject::Inbox { .. } => matches!(action, A::MarkAllRead | A::MarkAllDone),
        }
    }

    fn name(&self) -> String {
        match self {
            Subject::Pr(pr) => pr.to_string(),
            Subject::Issue(repo, number) => format!("{repo}#{number}"),
            Subject::Run(..) => "the run".to_owned(),
            Subject::Job(..) => "the job".to_owned(),
            Subject::Thread { .. } => "the notification".to_owned(),
            Subject::Inbox { .. } => "your notifications".to_owned(),
            Subject::Alert(_) => "the alert".to_owned(),
            Subject::Discussion(..) => "the discussion".to_owned(),
        }
    }
}

/// What an action would change here: the page's own subject (a pull
/// request, its files, an issue, a run, a job), or on a list, the
/// selected row's (in the inbox, its thread is what's marked read).
pub(crate) fn subject(state: &State, action: Action) -> Option<Subject> {
    subject_or(state, action, || here(state))
}

/// [`subject`], with what's on screen or its row (`here`) asked only for
/// the actions it's for.
fn subject_or(
    state: &State,
    action: Action,
    here: impl FnOnce() -> Option<Subject>,
) -> Option<Subject> {
    match action {
        Action::MarkRead | Action::MarkDone => thread(state),
        Action::MarkAllRead | Action::MarkAllDone => match state.route()? {
            Route::Search(search::Notifications { query }) => Some(Subject::Inbox {
                query: query.clone(),
            }),
            _ => None,
        },
        _ => here(),
    }
}

/// The page's own subject, or the selected row's.
fn here(state: &State) -> Option<Subject> {
    Subject::on_screen(state).or_else(|| {
        let p = state.screen().page()?;
        let url = p.selected_link()?.url()?;
        match crate::route::Dest::from_url(url).target {
            crate::route::Target::Page(route) => Subject::of(&route),
            crate::route::Target::Files(of) => of.pr().cloned().map(Subject::Pr),
            crate::route::Target::External(_) => None,
        }
    })
}

/// The issue `number` in `repo`, loaded.
pub(crate) fn issue<'a>(state: &'a State, repo: &RepoId, number: u64) -> Option<&'a IssueDetail> {
    let key = DataKey::Issue(repo.clone(), number);
    state.picked::<Option<Box<IssueDetail>>>(&key)?.as_deref()
}

/// The selected notification's thread: the inbox's rows are its
/// notifications, in order.
fn thread(state: &State) -> Option<Subject> {
    let p = state.screen().page()?;
    let Route::Search(search::Notifications { query }) = &p.route else { return None };
    let key = DataKey::Notifications(query.clone());
    let inbox = state.picked::<Inbox>(&key)?;
    // The rows are its notifications, in order, after any invitations.
    let url = p.selected_link().and_then(crate::ui::page::Link::url)?;
    let at = p.selected.and_then(|i| inbox.list.items.get(i));
    let n =
        (at.filter(|n| n.url == url)).or_else(|| inbox.list.items.iter().find(|n| n.url == url))?;
    Some(Subject::Thread {
        id: n.id.clone(),
        query: query.clone(),
    })
}

/// Where `action` works, for when it doesn't here.
fn elsewhere(action: Action) -> &'static str {
    match action {
        Action::MarkRead | Action::MarkDone => "That works on a notification in your inbox",
        Action::MarkAllRead | Action::MarkAllDone => "That works in your inbox",
        Action::Close => {
            "Closing works on an issue, a pull request, a discussion, a security alert or a running workflow run (or its row)"
        }
        Action::Rerun => "Re-running works on a workflow run or a job",
        _ => "That works on a pull request (or its row in a list)",
    }
}

/// `remote`'s data; `None` until it's loaded; why it couldn't load.
fn loaded<'a, T>(
    remote: Option<&'a crate::state::Remote<T>>,
    name: &str,
) -> Result<Option<&'a T>, String> {
    match remote {
        Some(r) if r.data.is_some() => Ok(r.data.as_ref()),
        Some(r) if !r.loading && r.error.is_some() => Err(format!(
            "Couldn't load {name}: {}",
            r.error.as_deref().unwrap_or_default()
        )),
        _ => Ok(None),
    }
}

/// `key`'s data, as a `T`; `None` until it's loaded; why it couldn't
/// load, or what GitHub sent instead.
fn loaded_as<'a, T: Picked + ?Sized>(
    state: &'a State,
    key: &DataKey,
    name: &str,
) -> Result<Option<&'a T>, String> {
    let Some(data) = loaded(state.remote(key), name)? else { return Ok(None) };
    let picked = T::pick(data).ok_or_else(|| format!("GitHub sent something else for {name}"));
    picked.map(Some)
}

fn plan_here(state: &State, subject: &Subject, action: Action) -> Result<Plan, String> {
    if !subject.fits(action) {
        return Err(elsewhere(action).to_owned());
    }
    let name = subject.name();
    match subject {
        Subject::Pr(pr) => {
            let loaded = loaded(state.pr_remote(pr), &name)?;
            let Some(detail) = loaded.and_then(PrDetail::pick) else { return Ok(Plan::Load) };
            pr_plan(state, pr, detail, action)
        }
        Subject::Issue(repo, number) => {
            let key = DataKey::Issue(repo.clone(), *number);
            let issue = loaded_as::<Option<Box<IssueDetail>>>(state, &key, &name)?;
            let Some(issue) = issue else { return Ok(Plan::Load) };
            // A number that's a pull request is one.
            let Some(issue) = issue else { return Err(elsewhere(action).to_owned()) };
            let id = || issue.id.clone();
            let close = |reason| Change::CloseIssue {
                issue: id(),
                reason,
            };
            Ok(match issue.state {
                IssueState::Open if !issue.can_close => return Err(CANT_CLOSE.into()),
                IssueState::Open => Plan::Ask(
                    format!("Close {name}?"),
                    Vec::new(),
                    vec![
                        ("Close as completed".into(), close(CloseReason::Completed)),
                        (
                            "Close as not planned".into(),
                            close(CloseReason::NotPlanned),
                        ),
                        // Which one it duplicates is chosen next.
                        (
                            "Duplicate…".into(),
                            Change::Manage(crate::api::manage::Manage::CloseAsDuplicate {
                                issue: id(),
                                of: None,
                            }),
                        ),
                    ],
                ),
                _ if !issue.can_reopen => return Err(CANT_REOPEN.into()),
                IssueState::Closed | IssueState::NotPlanned => Plan::Ask(
                    format!("Reopen {name}?"),
                    Vec::new(),
                    vec![("Reopen".into(), Change::ReopenIssue { issue: id() })],
                ),
            })
        }
        Subject::Run(repo, run, attempt) => {
            let key = DataKey::Run(repo.clone(), *run, *attempt);
            let Some(run) = loaded_as::<WorkflowRun>(state, &key, &name)? else {
                return Ok(Plan::Load);
            };
            let about = RunAbout {
                id: run.id,
                name: format!("{} #{}", run.name, run.number),
                outcome: run.outcome,
            };
            run_plan(state, repo, &about, None, action)
        }
        Subject::Job(repo, _, job) => {
            let key = DataKey::Job(repo.clone(), *job);
            let Some(job) = loaded_as::<Job>(state, &key, &name)? else {
                return Ok(Plan::Load);
            };
            // A job can end while its run goes on: it's the run that's
            // cancelled or re-run.
            let about = RunAbout {
                id: job.run_id,
                name: format!("{} #{}", job.run.name, job.run.number),
                outcome: job.run.outcome,
            };
            run_plan(state, repo, &about, Some(job), action)
        }
        Subject::Thread { id, query } => {
            let key = DataKey::Notifications(query.clone());
            let Some(inbox) = loaded_as::<Inbox>(state, &key, &name)? else {
                return Ok(Plan::Load);
            };
            let n = (inbox.list.items.iter())
                .find(|n| n.id == *id)
                .ok_or("It's no longer in your inbox")?;
            match action {
                Action::MarkRead if !n.unread => Err("It's read already".into()),
                Action::MarkRead => Ok(Plan::Do(Change::MarkRead { thread: id.clone() })),
                _ => Ok(Plan::Do(Change::MarkDone {
                    thread: crate::api::notifications::ThreadAt::of(n),
                })),
            }
        }
        Subject::Inbox { query } => {
            let key = DataKey::Notifications(query.clone());
            let Some(list) = loaded_as::<Inbox>(state, &key, &name)? else {
                return Ok(Plan::Load);
            };
            let fetched = (state.remote(&key)).and_then(|r| r.cached_at.or(r.fetched_at));
            inbox::plan(query, list, fetched, action)
        }
        Subject::Alert(a) => crate::security::plan(state, a),
        Subject::Discussion(of, number) => {
            loaded(state.remote(&subject.need()), &name)?;
            crate::manage::discussion_close(state, of, *number)
        }
    }
}

fn pr_plan(state: &State, pr: &PrRef, d: &PrDetail, action: Action) -> Result<Plan, String> {
    let open = d.state.is_open();
    let key = |a: Action| state.first_key(a);
    let not_open = || match d.state {
        PrState::Merged => "It's merged".to_owned(),
        _ => format!("It's closed: {} reopens it", key(Action::Close)),
    };
    let readiness = d.readiness();
    match action {
        Action::Merge if readiness == Readiness::Draft => Err(format!(
            "A draft can't be merged: {} marks it ready for review",
            key(Action::ReadyForReview)
        )),
        Action::Merge | Action::UpdateBranch | Action::Approve if !open => Err(not_open()),
        Action::Merge => merge::plan(state, pr, d),
        Action::UpdateBranch if readiness == Readiness::Conflicts => Err(format!(
            "It conflicts with {}: resolve conflicts locally and push",
            d.base_ref,
        )),
        Action::Close => {
            let (title, label, reopen) = match d.state {
                PrState::Merged => {
                    return Err("It's merged: a merged pull request can't be reopened".into());
                }
                PrState::Open | PrState::Draft if !d.may.close => return Err(CANT_CLOSE.into()),
                PrState::Open | PrState::Draft => {
                    (format!("Close {pr}?"), "Close pull request", false)
                }
                PrState::Closed if !d.may.reopen => return Err(CANT_REOPEN.into()),
                PrState::Closed => (format!("Reopen {pr}?"), "Reopen", true),
            };
            let facts = if reopen {
                Vec::new()
            } else {
                let again = format!("Its branch stays; {} reopens it", key(Action::Close));
                vec![(again, false)]
            };
            let change = Change::SetPrOpen {
                pr: d.id.clone(),
                open: reopen,
            };
            Ok(Plan::Ask(title, facts, vec![(label.into(), change)]))
        }
        Action::ReadyForReview if d.state == PrState::Draft && !d.may.edit => {
            Err("Marking it ready takes its author or write access".into())
        }
        Action::ReadyForReview if d.state == PrState::Draft => {
            Ok(Plan::Do(Change::ReadyForReview { pr: d.id.clone() }))
        }
        Action::ReadyForReview if open && !d.may.edit => {
            Err("Converting it to a draft takes its author or write access".into())
        }
        Action::ReadyForReview if open => Ok(Plan::Ask(
            format!("Convert {pr} to a draft?"),
            vec![(
                format!(
                    "It can't be merged until it's marked ready again ({})",
                    key(Action::ReadyForReview)
                ),
                false,
            )],
            vec![(
                "Convert to draft".into(),
                Change::Manage(crate::api::manage::Manage::ConvertToDraft { pr: d.id.clone() }),
            )],
        )),
        Action::ReadyForReview => Err(not_open()),
        Action::UpdateBranch if !d.may.push_head => Err(format!(
            "Updating it pushes to its branch, {}, which you can't push to",
            d.head_ref
        )),
        // GitHub only says it's behind when the repository requires it up
        // to date; the comparison says so either way.
        Action::UpdateBranch if d.behind_by == Some(0) && d.merge_state != MergeState::Behind => {
            Err(format!("It's up to date with {}", d.base_ref))
        }
        Action::UpdateBranch => {
            let update = |rebase| Change::UpdateBranch {
                pr: d.id.clone(),
                rebase,
                head: d.head_oid.clone(),
            };
            let mut choices = vec![(format!("Merge {} into it", d.base_ref), update(false))];
            if d.merge_methods.contains(&MergeMethod::Rebase) {
                choices.push((format!("Rebase it on {}", d.base_ref), update(true)));
            }
            let facts = vec![(
                format!(
                    "Its branch, {}, is {}; updating pushes to it",
                    d.head_ref,
                    behind(d)
                ),
                false,
            )];
            Ok(Plan::Ask(format!("Update {pr}'s branch?"), facts, choices))
        }
        Action::Approve if state.viewer.as_deref() == Some(d.author.as_str()) => {
            Err("You can't approve your own pull request".into())
        }
        Action::Approve => Ok(Plan::Approve(pr.clone())),
        _ => Err(elsewhere(action).to_owned()),
    }
}

/// "3 commits behind main".
fn behind(d: &PrDetail) -> String {
    match d.behind_by {
        Some(1) => format!("1 commit behind {}", d.base_ref),
        Some(n) => format!("{n} commits behind {}", d.base_ref),
        None => format!("behind {}", d.base_ref),
    }
}

/// What's worth knowing before merging (what stops it is refused before).
fn merge_facts(state: &State, d: &PrDetail) -> Vec<(String, bool)> {
    let mut facts = vec![(format!("Into {} from {}", d.base_ref, d.head_ref), false)];
    facts.push(match d.checks {
        Some(ChecksState::Passing) => ("Checks passed".into(), false),
        Some(ChecksState::Failing) => ("Some checks failed".into(), true),
        Some(ChecksState::Pending) => ("Checks are still running".into(), true),
        None => ("No checks".into(), false),
    });
    facts.extend(d.review.map(|review| match review {
        ReviewDecision::Approved => ("Approved".into(), false),
        ReviewDecision::ChangesRequested => ("Changes were requested".into(), true),
        ReviewDecision::ReviewRequired => ("A review is required".into(), true),
    }));
    facts.push(match d.readiness() {
        Readiness::Checking => (
            "GitHub is still working out whether it can merge".into(),
            true,
        ),
        Readiness::Behind => (
            format!(
                "Its branch is behind {}, which must be up to date: {} updates it",
                d.base_ref,
                state.first_key(Action::UpdateBranch)
            ),
            false,
        ),
        Readiness::Blocked if d.may.merge_as_admin => (
            "A required review or check is missing: you'd merge as an administrator".into(),
            true,
        ),
        Readiness::Blocked => ("A required review or check is missing".into(), true),
        _ if d.merge_state == MergeState::Unstable => (
            "No failed check is required, so GitHub will merge it".into(),
            false,
        ),
        _ => ("Ready to merge".into(), false),
    });
    if d.readiness() != Readiness::Behind && d.behind_by.is_some_and(|n| n > 0) {
        let update = state.first_key(Action::UpdateBranch);
        facts.push((
            format!("Its branch is {} ({update} updates it)", behind(d)),
            false,
        ));
    }
    facts
}

/// The run an action on a run's page or a job's is about.
struct RunAbout {
    id: u64,
    /// "CI #12".
    name: String,
    outcome: CheckOutcome,
}

/// Cancelling (`Close`) or re-running a run, from its page (`job: None`)
/// or one of its jobs'.
fn run_plan(
    state: &State,
    repo: &RepoId,
    run: &RunAbout,
    job: Option<&Job>,
    action: Action,
) -> Result<Plan, String> {
    if state.overview(repo).is_some_and(|o| !o.can_write) {
        return Err(format!(
            "Re-running and cancelling take write access to {repo}"
        ));
    }
    let running = run.outcome == CheckOutcome::Pending;
    let name = &run.name;
    match action {
        Action::Close if running => {
            let change = Change::CancelRun {
                repo: repo.clone(),
                run: run.id,
            };
            Ok(Plan::Ask(
                format!("Cancel {name}?"),
                vec![("Jobs still running stop where they are".into(), false)],
                vec![("Cancel the run".into(), change)],
            ))
        }
        Action::Close => Err("The run has finished: there's nothing to cancel".into()),
        _ if running => Err(format!(
            "The run is still going: {} cancels it",
            state.first_key(Action::Close)
        )),
        _ => {
            let rerun = |failed_only| Change::Rerun {
                repo: repo.clone(),
                run: run.id,
                failed_only,
            };
            let mut choices = Vec::new();
            if let Some(job) = job {
                let change = Change::RerunJob {
                    repo: repo.clone(),
                    job: job.id,
                };
                choices.push(("Re-run this job".to_owned(), change));
            }
            if matches!(run.outcome, CheckOutcome::Failure | CheckOutcome::Cancelled) {
                choices.push(("Re-run failed jobs".to_owned(), rerun(true)));
            }
            choices.push(("Re-run all jobs".to_owned(), rerun(false)));
            Ok(Plan::Ask(format!("Re-run {name}?"), Vec::new(), choices))
        }
    }
}

/// The change chosen in a question about what an action changes.
pub fn confirmed(state: &mut State, change: Change, about: Subject) -> Cmds {
    // A revert or a transfer answers with what it made; a duplicate is
    // chosen first.
    if let Some(cmds) = crate::manage::confirmed(state, &change, &about) {
        return cmds;
    }
    crate::forms::sending(state);
    send(change, By::Confirm(about)).into()
}

/// A change sent to GitHub, and what sent it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Changing {
    pub change: Change,
    pub by: By,
}

/// Sends `change` to GitHub; its answer goes back to `by`.
pub fn send(change: Change, by: By) -> Cmd {
    Cmd::Work(Changing { change, by }.into())
}

impl work::Job for Changing {
    type Out = ();

    async fn run(&self, cx: &Cx) -> Result<(), Failure> {
        Ok(cx.gh.change(&self.change).await?)
    }

    fn done(self, state: &mut State, result: Result<(), Failure>) -> Cmds {
        on_changed(state, &self.change, self.by, result)
    }
}

/// GitHub's answer to a change, back to what sent it. Whatever was shown
/// is fetched again (a write marks everything stale), so the page ends up
/// as GitHub has it.
fn on_changed(state: &mut State, change: &Change, by: By, result: Result<(), Failure>) -> Cmds {
    // The dialog or the composer that sent it, if it's still waiting.
    let sender = match (&by, &state.overlay) {
        (By::Confirm(_), Some(Overlay::Ask(c))) => {
            c.sent.sending()
                && (c.choices.get(c.selected))
                    .is_some_and(|(_, sent)| matches!(sent, Answer::Change(c) if c == change))
        }
        (By::Compose | By::Reply(_) | By::Edit(_), Some(Overlay::Compose(c))) => c.sent.sending(),
        _ => false,
    };
    match result {
        Ok(()) => {
            if sender {
                state.overlay = None;
            }
            state.info(spec(change).done);
            // The unread count follows, as the inbox does.
            let mut cmds = Cmds::new();
            if notifies(change) {
                cmds.extend(state.ensure(DataKey::Unread, true));
            }
            if let Change::Edit(_) = change {
                cmds.extend(crate::edit::after(state));
            }
            cmds.extend(crate::manage::after(state, change));
            match by {
                // It shows in its thread.
                By::Reply(pr) => return Cmd::Api(Api::FetchThreads(pr)).into(),
                By::Confirm(_) | By::Act(_) | By::Edit(_) | By::Compose | By::Star => {}
            }
            cmds.extend(state.load_visible(false));
            cmds
        }
        Err(err) => {
            tracing::warn!(?change, %err, "a change to GitHub failed");
            if let Change::Star { repo, starred, .. } = change {
                nav::set_starred(state, repo, !starred);
            }
            let text = failure(change, &err);
            // What was written comes back to edit.
            let mut cmds = if sender
                && let Some(Overlay::Ask(confirm)) = &mut state.overlay
                && let Some((target, written)) = confirm.back.take()
            {
                state.compose(target, &written)
            } else {
                Cmds::new()
            };
            if sender {
                cmds.extend(crate::forms::say(state, text));
            } else {
                state.error(text);
            }
            cmds
        }
    }
}

/// After GitHub's data arrives: runs an action that waited for what it's
/// about, and plans an open confirmation again, so it says what's true
/// now, or closes, saying why, if the change no longer applies.
pub fn follow(state: &mut State) -> Cmds {
    let mut cmds = Cmds::new();
    // An action asked for before what it's about loaded.
    if let Some(p) = state.pending.clone() {
        if state.route() != p.route.as_ref() {
            state.pending = None;
        } else if !matches!(loaded(state.remote(&p.subject.need()), ""), Ok(None)) {
            state.pending = None;
            if state.may_prompt() {
                cmds.extend((p.then)(state, p.subject, p.action));
            } else {
                let key = state.first_key(p.action);
                state.info(format!(
                    "Action on {} cancelled: {key} tries again",
                    p.subject.name()
                ));
            }
        }
    }
    let Some(Overlay::Ask(ask)) = &state.overlay else { return cmds };
    // Another module's question (deleting a comment, a form's) is its own.
    let About::Act(action, about) = &ask.about else { return cmds };
    if ask.sent.sending() || !ACTIONS.contains(action) {
        return cmds;
    }
    if let Subject::Pr(pr) = about
        && let Some((_, Answer::Change(change))) = ask.choices.get(ask.selected)
        && let Change::Merge { head, .. }
        | Change::EnableAutoMerge { head, .. }
        | Change::Enqueue { head, .. }
        | Change::UpdateBranch { head, .. } = change
        && state.pr(pr).is_some_and(|d| d.head_oid != *head)
    {
        state.overlay = None;
        state.info("New commits arrived: review them before trying again");
        return cmds;
    }
    let planned = plan_here(state, about, *action);
    match (planned, &mut state.overlay) {
        (Err(why), _) => {
            state.overlay = None;
            state.info(why);
        }
        (Ok(Plan::Do(_) | Plan::Approve(_) | Plan::Dismiss(_)), _) => {
            state.overlay = None;
            state.info("That change no longer applies");
        }
        (Ok(Plan::Ask(title, facts, choices)), Some(Overlay::Ask(ask))) => {
            // A refresh can advance the cutoff without changing the question.
            // Keep the original cutoff: only mark what was shown when asked.
            if let [(_, Answer::Change(Change::MarkAllRead { repo, .. }))] = ask.choices.as_slice()
                && let [(_, Change::MarkAllRead { repo: new, .. })] = choices.as_slice()
                && repo == new
                && ask.title == title
                && ask.facts == facts
            {
                return cmds;
            }
            let choices = answers(choices);
            let selected = ask
                .choices
                .get(ask.selected)
                .and_then(|(_, chosen)| choices.iter().position(|(_, answer)| answer == chosen));
            let Some(selected) = selected else {
                state.overlay = None;
                state.info("That choice no longer applies");
                return cmds;
            };
            ask.selected = selected;
            (ask.title, ask.facts, ask.choices) = (title, facts, choices);
        }
        _ => {}
    }
    cmds
}

/// Whether a change is to your notifications.
fn notifies(change: &Change) -> bool {
    matches!(
        change,
        Change::MarkRead { .. }
            | Change::MarkDone { .. }
            | Change::MarkAllRead { .. }
            | Change::MarkEach { .. }
    )
}

/// Everything a change says about itself: while running, if refused,
/// once done, and what fine-grained permission it needs.
pub(crate) struct Spec {
    pub doing: &'static str,
    pub refused: &'static str,
    pub done: std::borrow::Cow<'static, str>,
    pub needs: &'static str,
}

impl Spec {
    pub(crate) fn new(
        doing: &'static str,
        refused: &'static str,
        done: impl Into<std::borrow::Cow<'static, str>>,
        needs: &'static str,
    ) -> Self {
        Self {
            doing,
            refused,
            done: done.into(),
            needs,
        }
    }
}

/// What a change is doing while GitHub answers: "Merging".
pub(crate) fn doing(change: &Change) -> std::borrow::Cow<'static, str> {
    spec(change).doing.into()
}

fn spec(change: &Change) -> Spec {
    use std::borrow::Cow;
    const PR_CONTENTS: &str = "Contents: write and Pull requests: write";
    const PR: &str = "Pull requests: write";
    const ISSUES: &str = "Issues: write";
    const ACTIONS: &str = "Actions: write";
    const NOTIF: &str = "Notifications (classic tokens only)";
    match change {
        Change::Comment { .. } => Spec::new(
            "Posting",
            "the comment",
            "Comment posted",
            "Issues or Pull requests: write",
        ),
        Change::CommitComment { .. } => Spec::new(
            "Posting",
            "the comment",
            "Comment posted",
            "Contents: write",
        ),
        Change::Reply { .. } => Spec::new("Posting", "the reply", "Reply posted", PR),
        Change::Star {
            repo,
            starred: true,
            ..
        } => Spec::new(
            "Starring",
            "the star",
            format!("Starred {repo}"),
            "Starring: write",
        ),
        Change::Star { repo, .. } => Spec::new(
            "Unstarring",
            "removing the star",
            format!("Unstarred {repo}"),
            "Starring: write",
        ),
        Change::Merge { .. } => Spec::new("Merging", "the merge", "Merged", PR_CONTENTS),
        Change::EnableAutoMerge { .. } => Spec::new(
            "Enabling auto-merge",
            "enabling auto-merge",
            "Auto-merge enabled: it merges when ready",
            PR_CONTENTS,
        ),
        Change::DisableAutoMerge { .. } => Spec::new(
            "Disabling auto-merge",
            "disabling auto-merge",
            "Auto-merge disabled",
            PR,
        ),
        Change::Enqueue { .. } => Spec::new(
            "Adding it to the merge queue",
            "adding it to the merge queue",
            "Added to the merge queue",
            PR_CONTENTS,
        ),
        Change::Dequeue { .. } => Spec::new(
            "Removing it from the merge queue",
            "removing it from the merge queue",
            "Removed from the merge queue",
            PR,
        ),
        Change::SetPrOpen { open: true, .. } => {
            Spec::new("Reopening", "reopening it", "Reopened", PR)
        }
        Change::SetPrOpen { .. } => Spec::new("Closing", "closing it", "Closed", PR),
        Change::CloseIssue { reason, .. } => Spec::new(
            "Closing",
            "closing it",
            if *reason == CloseReason::NotPlanned {
                "Closed as not planned"
            } else {
                "Closed as completed"
            },
            ISSUES,
        ),
        Change::ReopenIssue { .. } => Spec::new("Reopening", "reopening it", "Reopened", ISSUES),
        Change::ReadyForReview { .. } => Spec::new(
            "Marking it ready for review",
            "marking it ready for review",
            "Ready for review",
            PR,
        ),
        Change::UpdateBranch { rebase, .. } => Spec::new(
            "Updating the branch",
            "updating the branch",
            if *rebase {
                "Branch rebased"
            } else {
                "Branch updated"
            },
            PR_CONTENTS,
        ),
        Change::Rerun { failed_only, .. } => Spec::new(
            "Asking GitHub to re-run it",
            "the re-run",
            if *failed_only {
                "Re-running the failed jobs"
            } else {
                "Re-running the run"
            },
            ACTIONS,
        ),
        Change::RerunJob { .. } => Spec::new(
            "Asking GitHub to re-run it",
            "the re-run",
            "Re-running the job",
            ACTIONS,
        ),
        Change::CancelRun { .. } => Spec::new(
            "Cancelling the run",
            "cancelling the run",
            "Cancelling the run",
            ACTIONS,
        ),
        Change::MarkRead { .. } => {
            Spec::new("Marking it read", "marking it read", "Marked read", NOTIF)
        }
        Change::MarkDone { .. } => {
            Spec::new("Marking it done", "marking it done", "Marked done", NOTIF)
        }
        Change::MarkAllRead { .. } => Spec::new(
            "Marking them read",
            "marking them read",
            "Marked read",
            NOTIF,
        ),
        Change::MarkEach { threads, done } => {
            let state = if *done { "done" } else { "read" };
            let (doing, refused) = if *done {
                ("Marking them done", "marking them done")
            } else {
                ("Marking them read", "marking them read")
            };
            let msg = match threads.len() {
                1 => format!("Marked 1 notification {state}"),
                n => format!("Marked {n} notifications {state}"),
            };
            Spec::new(doing, refused, msg, NOTIF)
        }
        Change::Edit(edit) => {
            let (doing, refused) = crate::edit::said(edit);
            Spec::new(
                doing,
                refused,
                crate::edit::done(edit),
                "Issues or Pull requests: write",
            )
        }
        Change::Discussion(d) => {
            let (doing, refused) = crate::discuss::said(d);
            Spec::new(
                doing,
                refused,
                crate::discuss::done(d),
                "Discussions: write",
            )
        }
        Change::Alert(c) => {
            let (doing, refused) = crate::security::said(c);
            Spec::new(
                doing,
                refused,
                Cow::Owned(crate::security::done(c)),
                crate::security::needs(c),
            )
        }
        Change::Manage(m) => crate::manage::spec(m),
    }
}

/// Why a change failed, in GitHub's words, and the permission it needs
/// when GitHub says the token lacks one.
fn failure(change: &Change, err: &Failure) -> String {
    let s = spec(change);
    let what = s.refused;
    let reason = err.to_string();
    // GitHub refuses with 403 for other reasons too ("already running"),
    // so only its words say it's a permission.
    let denied = matches!(
        err.api(),
        Some(ApiError::Http { .. } | ApiError::GraphQl(_))
    ) && {
        let reason = reason.to_lowercase();
        ["not accessible", "permission", "must have", "forbidden"]
            .iter()
            .any(|s| reason.contains(s))
    };
    let refused = format!("GitHub refused {what}: {reason}");
    if !denied {
        return refused;
    }
    let needs = s.needs;
    let scope: String = match change {
        Change::Alert(_) => format!(
            "a fine-grained token needs {needs}; a classic one, the security_events or repo scope"
        ),
        // Fine-grained tokens can't read notifications at all.
        _ if notifies(change) => {
            "notifications take a classic token with the notifications or repo scope".into()
        }
        _ => format!("a fine-grained token needs {needs}; a classic one, the repo scope"),
    };
    format!("{refused}. Your token may lack the permission: {scope}")
}

/// What issue and pull request actions add: their own actions, wherever
/// what they're about is.
pub const FEATURE: crate::features::Feature = crate::features::Feature {
    owns: &ACTIONS,
    act,
    offers,
    follow,
    ..crate::features::Feature::NONE
};

/// The changes the menu offers for what's on screen, and why one can't be
/// made now, if it can't.
fn offers(state: &State, out: &mut Vec<crate::nav::Doable>) {
    // What's on screen, or its row, found once for all of them.
    let here = here(state);
    let rows = (ACTIONS.into_iter()).filter_map(|action| {
        let subject = subject_or(state, action, || here.clone()).filter(|s| s.fits(action))?;
        let label = match (action, &subject) {
            (Action::Close, Subject::Run(..) | Subject::Job(..)) => "Cancel the run",
            (Action::Close, Subject::Alert(_)) => "Dismiss or reopen the alert",
            (Action::Close, Subject::Discussion(..)) => "Close or reopen the discussion",
            (Action::ReadyForReview, Subject::Pr(pr)) => match state.pr(pr) {
                Some(d) if d.state.is_open() && d.state != PrState::Draft => "Convert to draft",
                _ => "Mark the draft ready for review",
            },
            (Action::Close, _) => "Close or reopen",
            (Action::Merge, Subject::Pr(pr)) => {
                state.pr(pr).map_or(action.description(), merge::label)
            }
            (action, _) => action.description(),
        };
        let short = match action {
            Action::Merge => "merge",
            Action::Approve => "approve",
            Action::Rerun => "re-run",
            Action::MarkRead => "read",
            Action::MarkDone => "done",
            Action::MarkAllRead => "all read",
            Action::MarkAllDone => "all done",
            _ => "",
        };
        let why = plan_here(state, &subject, action).err();
        Some(crate::nav::row("Change", action, label, short, why))
    });
    out.extend(rows);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A refusal names a missing permission only when GitHub's words say
    /// that's what it is: it also answers 403 for a run already going.
    #[test]
    fn only_a_permission_refusal_names_the_permission() {
        let rerun = Change::RerunJob {
            repo: RepoId::new("o", "r"),
            job: 9,
        };
        let refused = |message: &str| {
            Failure::from(ApiError::Http {
                status: 403,
                message: message.into(),
            })
        };
        let busy = failure(
            &rerun,
            &refused("The workflow run containing this job is already running"),
        );
        assert_eq!(
            busy,
            "GitHub refused the re-run: The workflow run containing this job is already running"
        );
        let denied = failure(
            &rerun,
            &refused("Resource not accessible by personal access token"),
        );
        assert!(denied.contains("Actions: write"), "{denied}");
    }
}
