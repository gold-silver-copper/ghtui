//! What GitHub's sidebar and menus do to an issue, a pull request or a
//! discussion besides editing it: a pull request's branch deleted after
//! it's merged (and restored), its base changed, a merged one reverted;
//! a conversation locked, an issue pinned, transferred or given a branch,
//! its sub-issues and what blocks it; a comment hidden; a new discussion.
//! What a key does here is decided by [`plan`], which the key and the
//! menu both ask, from GitHub's word on what you may do. A change goes to
//! GitHub as a [`Change::Manage`] and the page follows it as
//! [`crate::act`] follows its own ([`shows`]); what makes something new
//! (a revert, a transfer, a discussion) is a job ([`Revert`], [`Transfer`],
//! [`Start`]), whose answer opens
//! what it made.

use crate::route::{Route, discussions};

use crate::api::browse::{DiscussionDetail, DiscussionsOf, IssueDetail, PrState};
use crate::api::change::Change;
use crate::api::manage::{
    Categories, Category, DiscussionReason, HideReason, IssueAt, LockReason, Manage, Target,
};
use crate::api::model::{Capped, NodeId, PrRef, RepoId};
use crate::ui::overlays::PaletteItem;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::act::{Step, Subject, issue};
use crate::data::DataKey;
use crate::keymap::Action;
use crate::nav::Doable;
use crate::picker::{fuzzy_score, listed};
use crate::state::{Cmds, Overlay, State};
use crate::ui::page::Link;
use crate::work::{self, Cx, Failure, Job};

/// The actions this module takes as its own.
pub const ACTIONS: [Action; 10] = [
    Action::DeleteBranch,
    Action::ChangeBase,
    Action::Revert,
    Action::Lock,
    Action::Pin,
    Action::Transfer,
    Action::HideComment,
    Action::SubIssues,
    Action::BlockedBy,
    Action::NewDiscussion,
];

// ---- where you are ------------------------------------------------------------------

/// The issue, pull request or discussion on screen (a pull request's
/// files are it too).
fn here(state: &State) -> Option<Subject> {
    Subject::on_screen(state).filter(|s| {
        matches!(
            s,
            Subject::Pr(_) | Subject::Issue(..) | Subject::Discussion(..)
        )
    })
}

fn discussion<'a>(state: &'a State, of: &DiscussionsOf, n: u64) -> Option<&'a DiscussionDetail> {
    state.picked::<DiscussionDetail>(&DataKey::Discussion(of.clone(), n))
}

/// A discussion's comments and their replies, the answer's first.
fn comments(d: &DiscussionDetail) -> impl Iterator<Item = &crate::api::browse::Comment> {
    let threads = d.answer.as_deref().into_iter().chain(&d.comments);
    threads.flat_map(|c| std::iter::once(&c.comment).chain(&c.replies))
}

const LOADING: &str = "It's still loading";

/// The repository new discussions go to here: a repository's
/// discussions, or one of them.
fn discussions_repo(state: &State) -> Option<RepoId> {
    match state.route()? {
        Route::Discussions(
            discussions::Discussions {
                of: DiscussionsOf::Repo(repo),
                ..
            }
            | discussions::Discussion {
                of: DiscussionsOf::Repo(repo),
                ..
            },
        ) => Some(repo.clone()),
        _ => None,
    }
}

/// A hidden or visible comment selected on the page: its node ID, what
/// to call it, and whether it's hidden, may be hidden, may be unhidden.
struct Said {
    id: NodeId,
    name: String,
    hidden: bool,
    can_hide: bool,
    can_unhide: bool,
}

/// The comment selected in the conversation on screen.
fn selected_comment(state: &State, about: &Subject) -> Result<Said, String> {
    let p = (state.screen().page()).ok_or("Hiding works on a comment in a conversation")?;
    let next = state.first_key(Action::Down);
    // A comment's box, or a hidden one's fold, which its anchor names.
    let (by, number) = match p.selected_link() {
        Some(Link::Quote { author, at, .. }) => (Some((author, at)), None),
        Some(Link::Review(crate::ui::page::ReviewLink::Fold(anchor))) => {
            let n = (anchor.strip_prefix("issuecomment-"))
                .or_else(|| anchor.strip_prefix("discussioncomment-"))
                .and_then(|n| n.parse::<u64>().ok());
            (None, n)
        }
        _ => (None, None),
    };
    if by.is_none() && number.is_none() {
        return Err(format!(
            "Select a comment first: {next} goes comment by comment"
        ));
    }
    let is = |c: &crate::api::browse::Comment| match by {
        Some((author, at)) => c.author == *author && c.created_at == *at,
        None => c.id.is_some() && c.id == number,
    };
    let found = match about {
        Subject::Issue(repo, number) => {
            let d = issue(state, repo, *number).ok_or(LOADING)?;
            d.comments().find(|c| is(c))
        }
        Subject::Pr(pr) => {
            let a = state.activity(pr).ok_or(LOADING)?;
            a.comments().find(|c| is(c))
        }
        Subject::Discussion(of, n) => {
            let d = discussion(state, of, *n).ok_or(LOADING)?;
            comments(d).find(|c| is(c))
        }
        _ => None,
    };
    let Some(c) = found else {
        return Err("Only a comment can be hidden: select one".into());
    };
    let id = (c.editable.as_ref())
        .map(|e| e.id.clone())
        .ok_or("GitHub didn't say what you may do with it")?;
    Ok(Said {
        id,
        name: format!("{}'s comment", c.author),
        hidden: c.hiding.reason.is_some(),
        can_hide: c.hiding.can_hide,
        can_unhide: c.hiding.can_unhide,
    })
}

// ---- what a key does --------------------------------------------------------------

/// Where `action` works, for when it doesn't here.
fn elsewhere(action: Action) -> String {
    match action {
        Action::DeleteBranch | Action::ChangeBase | Action::Revert => {
            "That works on a pull request".into()
        }
        Action::Lock => "Locking works on an issue, a pull request or a discussion".into(),
        Action::HideComment => {
            "Hiding works on a comment on an issue, a pull request or a discussion".into()
        }
        Action::NewDiscussion => "That works in a repository's discussions".into(),
        _ => "That works on an issue".into(),
    }
}

fn plan(state: &State, action: Action) -> Result<Step, String> {
    if action == Action::NewDiscussion {
        let repo = discussions_repo(state).ok_or_else(|| elsewhere(action))?;
        if state.overview(&repo).is_some_and(|o| !o.has_discussions) {
            return Err(format!("{repo} has discussions turned off"));
        }
        return pick(Pick::Category { repo });
    }
    let about = here(state).ok_or_else(|| elsewhere(action))?;
    if action == Action::HideComment {
        let said = selected_comment(state, &about)?;
        return match (said.hidden, said.can_hide, said.can_unhide) {
            (true, _, true) => Ok(Step::Send(
                Change::Manage(Manage::Unhide { comment: said.id }),
                about,
            )),
            (true, _, false) => Err(format!("GitHub doesn't let you unhide {}", said.name)),
            (false, true, _) => pick(Pick::Hide {
                about,
                comment: said.id,
                name: said.name,
            }),
            (false, false, _) => Err(format!(
                "GitHub doesn't let you hide {}: that takes its repository's triage access",
                said.name
            )),
        };
    }
    match &about {
        Subject::Pr(r) => pr_plan(state, r, action, about.clone()),
        Subject::Issue(repo, number) => {
            let d = issue(state, repo, *number).ok_or(LOADING)?;
            issue_plan(d, action, about.clone())
        }
        Subject::Discussion(of, n) => {
            let d = discussion(state, of, *n).ok_or(LOADING)?;
            match action {
                Action::Lock => lock_plan(d.locked, d.can_lock, &d.id, about.clone(), "discussion"),
                _ => Err(elsewhere(action)),
            }
        }
        _ => Err(elsewhere(action)),
    }
}

/// Locking: GitHub's reasons to choose from; unlocking, after asking.
fn lock_plan(
    locked: Option<crate::api::manage::Locked>,
    may: bool,
    id: &NodeId,
    about: Subject,
    what: &str,
) -> Result<Step, String> {
    if !may {
        let verb = if locked.is_some() { "unlock" } else { "lock" };
        return Err(format!(
            "GitHub doesn't let you {verb} it: that takes triage access"
        ));
    }
    if locked.is_none() {
        return pick(Pick::Lock {
            about,
            id: id.clone(),
        });
    }
    let unlock = Change::Manage(Manage::Unlock {
        subject: id.clone(),
    });
    Ok(crate::act::ask_one(
        Action::Lock,
        about,
        format!("Unlock the conversation on this {what}?"),
        vec![("Everyone will be able to comment again".into(), false)],
        "Unlock conversation",
        unlock,
    ))
}

fn pr_plan(state: &State, r: &PrRef, action: Action, about: Subject) -> Result<Step, String> {
    let d = state.pr(r).ok_or(LOADING)?;
    let same_repo = (d.head_repo.as_deref())
        .and_then(|h| h.split_once('/'))
        .is_some_and(|(o, n)| {
            o.eq_ignore_ascii_case(&r.repo.owner) && n.eq_ignore_ascii_case(&r.repo.name)
        });
    match action {
        Action::Lock => lock_plan(d.locked, d.sidebar.labels, &d.id, about, "pull request"),
        Action::DeleteBranch if d.state.is_open() => Err(format!(
            "It's still open: its branch, {}, is deleted once it's merged or closed",
            d.head_ref
        )),
        Action::DeleteBranch if !same_repo => Err(match &d.head_repo {
            Some(fork) => format!("Its branch is in {fork}, not here: its owner deletes it"),
            None => "Its branch's repository is gone".into(),
        }),
        Action::DeleteBranch if d.head_gone && !d.may.merge => Err(format!(
            "Restoring {} takes write access to {}",
            d.head_ref, r.repo
        )),
        Action::DeleteBranch if d.head_gone => Ok(Step::Send(
            Change::Manage(Manage::RestoreBranch {
                repo: r.repo.clone(),
                branch: d.head_ref.clone(),
                oid: d.head_oid.clone(),
            }),
            about,
        )),
        Action::DeleteBranch if !d.may.delete_head => Err(format!(
            "GitHub doesn't let you delete {}: it takes write access, and it may be protected or another pull request's",
            d.head_ref
        )),
        Action::DeleteBranch => Ok(Step::Send(
            Change::Manage(Manage::DeleteBranch {
                repo: r.repo.clone(),
                branch: d.head_ref.clone(),
            }),
            about,
        )),
        Action::ChangeBase if !d.state.is_open() => {
            Err("Only an open pull request's base can change".into())
        }
        Action::ChangeBase if !d.may.edit => {
            Err("Changing its base takes its author or write access".into())
        }
        Action::ChangeBase => pick(Pick::Base {
            pr: r.clone(),
            id: d.id.clone(),
            from: d.base_ref.clone(),
            head: same_repo.then(|| d.head_ref.clone()),
        }),
        Action::Revert if d.state != PrState::Merged => {
            Err("Only a merged pull request can be reverted".into())
        }
        Action::Revert if !d.may.merge => {
            Err(format!("Reverting it takes write access to {}", r.repo))
        }
        Action::Revert => {
            let revert = Change::Manage(Manage::Revert { pr: d.id.clone() });
            Ok(crate::act::ask_one(
                action,
                about,
                format!("Revert #{}?", r.number),
                vec![
                    (
                        format!(
                            "GitHub makes a branch undoing its changes, and a pull request of it into {}",
                            d.base_ref
                        ),
                        false,
                    ),
                    ("The new pull request opens".into(), false),
                ],
                "Revert",
                revert,
            ))
        }
        _ => Err(elsewhere(action)),
    }
}

fn issue_plan(d: &IssueDetail, action: Action, about: Subject) -> Result<Step, String> {
    let at = IssueAt {
        repo: d.repo.clone(),
        number: d.number,
    };
    let triage = d.sidebar.labels;
    match action {
        Action::Lock => lock_plan(d.locked, triage, &d.id, about, "issue"),
        Action::Pin if !d.can_write => {
            Err(format!("Pinning an issue takes write access to {}", d.repo))
        }
        Action::Pin => Ok(Step::Send(
            Change::Manage(Manage::Pin {
                issue: d.id.clone(),
                on: !d.pinned,
            }),
            about,
        )),
        Action::Transfer if !d.can_write => {
            Err(format!("Transferring takes write access to {}", d.repo))
        }
        Action::Transfer => pick(Pick::Transfer {
            issue: at,
            id: d.id.clone(),
        }),
        Action::SubIssues | Action::BlockedBy if !triage => {
            Err("GitHub doesn't let you change it: that takes triage access".into())
        }
        Action::SubIssues => pick(Pick::SubIssues {
            issue: at,
            id: d.id.clone(),
        }),
        Action::BlockedBy => pick(Pick::BlockedBy {
            issue: at,
            id: d.id.clone(),
        }),
        Action::Checkout if !d.can_write => {
            Err(format!("Making a branch takes write access to {}", d.repo))
        }
        Action::Checkout => pick(Pick::Branch {
            issue: at,
            id: d.id.clone(),
            title: d.title.clone(),
        }),
        _ => Err(elsewhere(action)),
    }
}

/// What managing issues and pull requests adds: its own actions, and
/// checking out a branch for the issue on screen.
pub const FEATURE: crate::features::Feature = crate::features::Feature {
    owns: &ACTIONS,
    takes: |state, action| {
        action == Action::Checkout && matches!(here(state), Some(Subject::Issue(..)))
    },
    act,
    offers: doables,
    ..crate::features::Feature::NONE
};

/// Runs one of its actions, or a branch's checkout for the issue on screen.
pub fn act(state: &mut State, action: Action) -> Cmds {
    crate::act::take(state, plan(state, action))
}

/// Choosing in one of this module's pickers.
#[expect(clippy::unnecessary_wraps, reason = "a plan's step")]
fn pick(pick: Pick) -> Result<Step, String> {
    Ok(Step::Pick(crate::picker::Kind::Manage(pick)))
}

/// The menu's rows where they apply.
pub fn doables(state: &State, out: &mut Vec<Doable>) {
    let row = |action, label: &'static str| {
        crate::nav::row("Change", action, label, "", plan(state, action).err())
    };
    if discussions_repo(state).is_some() {
        out.push(crate::nav::row(
            "Change",
            Action::NewDiscussion,
            "Start a new discussion",
            "new discussion",
            plan(state, Action::NewDiscussion).err(),
        ));
    }
    let Some(about) = here(state) else { return };
    let locked = match &about {
        Subject::Pr(r) => state.pr(r).map(|d| d.locked.is_some()),
        Subject::Issue(repo, n) => issue(state, repo, *n).map(|d| d.locked.is_some()),
        Subject::Discussion(of, n) => discussion(state, of, *n).map(|d| d.locked.is_some()),
        _ => None,
    };
    let lock = if locked == Some(true) {
        "Unlock the conversation"
    } else {
        "Lock the conversation"
    };
    out.push(row(Action::Lock, lock));
    if state.screen().page().is_some() {
        out.push(row(
            Action::HideComment,
            "Hide the selected comment, or unhide it",
        ));
    }
    match &about {
        Subject::Pr(r) => {
            let gone = state.pr(r).is_some_and(|d| d.head_gone);
            let branch = if gone {
                "Restore the branch"
            } else {
                "Delete the branch"
            };
            out.push(row(Action::DeleteBranch, branch));
            out.push(row(Action::ChangeBase, "Change the base branch"));
            out.push(row(Action::Revert, "Revert the pull request"));
        }
        Subject::Issue(repo, n) => {
            let pinned = issue(state, repo, *n).is_some_and(|d| d.pinned);
            out.push(row(
                Action::Pin,
                if pinned {
                    "Unpin the issue"
                } else {
                    "Pin the issue"
                },
            ));
            out.push(row(Action::Transfer, "Transfer the issue"));
            out.push(row(Action::SubIssues, "Add or remove sub-issues"));
            out.push(row(Action::BlockedBy, "Blocked by: add or remove"));
            out.push(row(Action::Checkout, "Create a branch for the issue"));
        }
        _ => {}
    }
}

// ---- pickers --------------------------------------------------------------------

/// What one of this module's pickers lists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pick {
    /// GitHub's reasons to lock a conversation.
    Lock {
        about: Subject,
        id: NodeId,
    },
    /// GitHub's reasons to hide a comment.
    Hide {
        about: Subject,
        comment: NodeId,
        name: String,
    },
    /// The branches a pull request's base can be.
    Base {
        pr: PrRef,
        id: NodeId,
        from: String,
        head: Option<String>,
    },
    /// The repositories an issue can move to.
    Transfer {
        issue: IssueAt,
        id: NodeId,
    },
    /// The issue one duplicates.
    Duplicate {
        issue: IssueAt,
        id: NodeId,
    },
    SubIssues {
        issue: IssueAt,
        id: NodeId,
    },
    BlockedBy {
        issue: IssueAt,
        id: NodeId,
    },
    /// A new branch's name, for an issue titled `title`.
    Branch {
        issue: IssueAt,
        id: NodeId,
        title: String,
    },
    /// Whether to check out a branch just made.
    Checkout {
        repo: RepoId,
        branch: String,
    },
    /// A new discussion's category.
    Category {
        repo: RepoId,
    },
}

impl Pick {
    pub fn title(&self) -> &'static str {
        match self {
            Pick::Lock { .. } => "Lock conversation",
            Pick::Hide { .. } => "Hide the comment as",
            Pick::Base { .. } => "Change the base branch",
            Pick::Transfer { .. } => "Transfer the issue to",
            Pick::Duplicate { .. } => "Close as a duplicate of",
            Pick::SubIssues { .. } => "Sub-issues",
            Pick::BlockedBy { .. } => "Blocked by",
            Pick::Branch { .. } => "Create a branch for the issue",
            Pick::Checkout { .. } => "Check out the branch?",
            Pick::Category { .. } => "New discussion: choose a category",
        }
    }

    pub fn placeholder(&self) -> &'static str {
        match self {
            Pick::Lock { .. } => "Choose a reason (optional), then ↵",
            Pick::Hide { .. } | Pick::Checkout { .. } => "Choose, then ↵",
            Pick::Base { .. } => "Find a branch",
            Pick::Transfer { .. } => "Find a repository",
            Pick::Duplicate { .. } => "#12, owner/repo#12, a link, or find one",
            Pick::SubIssues { .. } => "#12 adds · ↵ on ✓ removes · alt-↑↓ moves",
            Pick::BlockedBy { .. } => "#12 adds · ↵ on ✓ removes",
            Pick::Branch { .. } => "The branch's name",
            Pick::Category { .. } => "Find a category",
        }
    }

    /// What it lists, loaded when it opens.
    pub fn need(&self) -> Option<DataKey> {
        match self {
            Pick::Base { pr, .. } => Some(DataKey::Refs(pr.repo.clone())),
            Pick::Duplicate { issue, .. }
            | Pick::SubIssues { issue, .. }
            | Pick::BlockedBy { issue, .. } => Some(DataKey::OpenIssues(issue.repo.clone())),
            Pick::Transfer { issue, .. } => {
                Some(DataKey::MoveTargets(issue.repo.owner.to_string()))
            }
            Pick::Category { repo } => Some(DataKey::Categories(repo.clone())),
            _ => None,
        }
    }

    /// The text the field starts with.
    pub fn start(&self) -> Option<String> {
        match self {
            Pick::Branch { issue, title, .. } => Some(branch_name(issue.number, title)),
            _ => None,
        }
    }

    /// Whether choosing a row keeps the picker open.
    fn stays(&self) -> bool {
        matches!(self, Pick::SubIssues { .. } | Pick::BlockedBy { .. })
    }
}

/// GitHub's name for an issue's branch: its number, then its title's
/// words, lowercased and joined with dashes.
pub fn branch_name(number: u64, title: &str) -> String {
    let words: Vec<String> = title
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    let mut name = number.to_string();
    for w in words {
        if name.len() + 1 + w.len() > 60 {
            break;
        }
        name.push('-');
        name.push_str(&w);
    }
    name
}

type Rows = Vec<(PaletteItem, Option<Step>)>;

/// A picker's rows: what each says, and what choosing it does.
pub fn rows(state: &State, pick: &Pick, q: &str) -> Rows {
    match pick {
        Pick::Lock { about, id } => {
            let lock = |reason: Option<LockReason>| {
                Step::Send(
                    Change::Manage(Manage::Lock {
                        subject: id.clone(),
                        reason,
                    }),
                    about.clone(),
                )
            };
            let mut rows = Vec::new();
            if fuzzy_score(q, "Lock without a reason").is_some() {
                rows.push(crate::picker::entry(
                    "Lock without a reason",
                    "only collaborators can comment",
                    Some(lock(None)),
                ));
            }
            for reason in LockReason::ALL {
                let label = format!("Lock as {}", reason.said());
                if fuzzy_score(q, &label).is_some() {
                    rows.push(crate::picker::entry(label, "", Some(lock(Some(reason)))));
                }
            }
            rows
        }
        Pick::Hide {
            about,
            comment,
            name,
        } => (HideReason::ALL.into_iter())
            .filter(|r| fuzzy_score(q, r.label()).is_some())
            .map(|reason| {
                let change = Change::Manage(Manage::Hide {
                    comment: comment.clone(),
                    reason,
                });
                crate::picker::entry(
                    reason.label(),
                    format!("hides {name}"),
                    Some(Step::Send(change, about.clone())),
                )
            })
            .collect(),
        Pick::Base { pr, id, from, head } => base_rows(state, pr, id, from, head.as_deref(), q),
        Pick::Transfer { issue, id } => transfer_rows(state, issue, id, q),
        Pick::Duplicate { issue, id } => {
            let about = Subject::Issue(issue.repo.clone(), issue.number);
            let close = |of: IssueAt| {
                let change = Change::Manage(Manage::CloseAsDuplicate {
                    issue: id.clone(),
                    of: Some(of),
                });
                Step::Send(change, about.clone())
            };
            issue_rows(state, issue, q, &[], |of, title| {
                let label = format!("Duplicate of {} {title}", of.named(&issue.repo));
                crate::picker::entry(label, "closes it", Some(close(of)))
            })
        }
        Pick::SubIssues { issue, id } => relation_rows(state, issue, id, q, true),
        Pick::BlockedBy { issue, id } => relation_rows(state, issue, id, q, false),
        Pick::Branch { issue, id, .. } => {
            let name = q.trim();
            if name.is_empty() {
                return vec![crate::picker::entry("Type the branch's name", "", None)];
            }
            if let Some(why) = crate::route::ref_problem(name) {
                return vec![crate::picker::entry(why, "", None)];
            }
            let default = state
                .overview(&issue.repo)
                .and_then(|o| o.default_branch.clone())
                .unwrap_or_else(|| "the default branch".into());
            let change = Change::Manage(Manage::LinkBranch {
                issue: id.clone(),
                repo: issue.repo.clone(),
                name: name.to_owned(),
            });
            let about = Subject::Issue(issue.repo.clone(), issue.number);
            vec![crate::picker::entry(
                format!("Create {name} from {default}"),
                format!("linked to #{}", issue.number),
                Some(Step::Send(change, about)),
            )]
        }
        Pick::Checkout { repo, branch } => vec![
            crate::picker::entry(
                format!("Check out {branch}"),
                "in your clone",
                Some(Step::Start(
                    format!("Checking out {branch}…"),
                    crate::clone::Checkout {
                        repo: repo.clone(),
                        pr: None,
                        name: branch.clone(),
                        track: Some(branch.clone()),
                    }
                    .into(),
                )),
            ),
            crate::picker::entry("Not now", "", Some(Step::Cancel)),
        ],
        Pick::Category { repo } => category_rows(state, repo, q),
    }
}

fn base_rows(
    state: &State,
    pr: &PrRef,
    id: &NodeId,
    from: &str,
    head: Option<&str>,
    q: &str,
) -> Rows {
    let key = DataKey::Refs(pr.repo.clone());
    let refs = or_return!(listed::<crate::api::browse::Refs, _>(
        state,
        &key,
        "the branches"
    ));
    let mut hits: Vec<(usize, &String)> = (refs.branches.iter())
        .filter(|b| *b != from && Some(b.as_str()) != head)
        .filter_map(|b| Some((fuzzy_score(q, b)?, b)))
        .collect();
    hits.sort_by_key(|(score, _)| *score);
    let about = Subject::Pr(pr.clone());
    let mut rows: Rows = hits
        .into_iter()
        .map(|(_, base)| {
            let change = Change::Manage(Manage::ChangeBase {
                pr: id.clone(),
                base: base.clone(),
            });
            let confirm = crate::act::ask_one(
                Action::ChangeBase,
                about.clone(),
                format!("Change #{}'s base to {base}?", pr.number),
                vec![
                    (format!("From {from} to {base}"), false),
                    (
                        format!("Its commits and changes are then those not in {base}"),
                        false,
                    ),
                ],
                "Change base",
                change,
            );
            crate::picker::entry(base.clone(), "", Some(confirm))
        })
        .collect();
    if rows.is_empty() {
        rows.push(crate::picker::entry("No other branch matches", "", None));
    }
    if refs.branches.left_out() > 0 {
        let more = format!(
            "{} more branches GitHub didn't list",
            refs.branches.left_out()
        );
        rows.push(crate::picker::entry(more, "", None));
    }
    rows
}

fn transfer_rows(state: &State, issue: &IssueAt, id: &NodeId, q: &str) -> Rows {
    let owner = &issue.repo.owner;
    let key = DataKey::MoveTargets(owner.to_string());
    let targets = or_return!(listed::<Capped<Target>, _>(state, &key, "the repositories"));
    let about = Subject::Issue(issue.repo.clone(), issue.number);
    let mut rows: Rows = (targets.iter())
        .filter(|t| t.repo != issue.repo)
        .filter(|t| fuzzy_score(q, &t.repo.to_string()).is_some())
        .map(|t| {
            let change = Change::Manage(Manage::Transfer {
                issue: id.clone(),
                to: t.id.clone(),
                repo: t.repo.clone(),
            });
            let confirm = crate::act::ask_one(
                Action::Transfer,
                about.clone(),
                format!("Transfer #{} to {}?", issue.number, t.repo),
                vec![
                    (
                        "Its comments, assignees and labels GitHub can match go with it".into(),
                        false,
                    ),
                    (format!("Its page then is in {}", t.repo), false),
                ],
                "Transfer issue",
                change,
            );
            crate::picker::entry(t.repo.to_string(), "", Some(confirm))
        })
        .collect();
    if rows.is_empty() {
        rows.push(crate::picker::entry(
            format!("No other repository of {owner}'s that you can write to has issues on"),
            "an issue moves only within its owner",
            None,
        ));
    }
    if targets.left_out() > 0 {
        let more = format!("{owner}'s first 100 repositories, most recently pushed, are listed");
        rows.push(crate::picker::entry(more, "", None));
    }
    rows
}

/// Rows for issues: what's typed (`#12`, a link), then the repository's
/// open issues that match, but `skip` and the issue itself.
fn issue_rows(
    state: &State,
    issue: &IssueAt,
    q: &str,
    skip: &[IssueAt],
    row: impl Fn(IssueAt, &str) -> (PaletteItem, Option<Step>),
) -> Rows {
    let mut rows = Vec::new();
    let typed = IssueAt::parse(q, &issue.repo).filter(|t| t != issue && !skip.contains(t));
    if let Some(t) = &typed {
        rows.push(row(t.clone(), ""));
    }
    let key = DataKey::OpenIssues(issue.repo.clone());
    match crate::picker::listed::<Capped<(u64, String)>, _>(state, &key, "its open issues") {
        Ok(open) => {
            let listed = (open.iter())
                .map(|(n, title)| {
                    let at = IssueAt {
                        repo: issue.repo.clone(),
                        number: *n,
                    };
                    (at, title)
                })
                .filter(|(at, _)| at != issue && !skip.contains(at) && Some(at) != typed.as_ref())
                .filter(|(at, title)| {
                    typed.is_some() || fuzzy_score(q, &format!("#{} {title}", at.number)).is_some()
                });
            rows.extend(listed.map(|(at, title)| row(at, title)));
        }
        Err(why) => rows.extend(why),
    }
    rows
}

/// Sub-issues (`sub`) or what blocks the issue: those there now, which
/// choosing removes, then what to add.
fn relation_rows(state: &State, at: &IssueAt, id: &NodeId, q: &str, sub: bool) -> Rows {
    let Some(d) = issue(state, &at.repo, at.number) else {
        return vec![crate::picker::entry("Loading the issue…", "", None)];
    };
    let about = Subject::Issue(at.repo.clone(), at.number);
    let now = if sub { &d.sub_issues } else { &d.blocked_by };
    let change = |other: IssueAt, add: bool| {
        Change::Manage(if sub {
            Manage::SubIssue {
                parent: id.clone(),
                child: other,
                add,
            }
        } else {
            Manage::BlockedBy {
                issue: id.clone(),
                by: other,
                add,
            }
        })
    };
    let there: Vec<IssueAt> = now.iter().map(linked).collect();
    let typed = IssueAt::parse(q, &at.repo);
    let mut rows = Vec::new();
    for (l, other) in now.iter().zip(&there) {
        let label = format!("{} {}", other.named(&at.repo), l.title);
        let matches = match &typed {
            Some(t) => t == other,
            None => fuzzy_score(q, &label).is_some(),
        };
        if !matches {
            continue;
        }
        let verb = if sub {
            "removes it"
        } else {
            "no longer blocked by it"
        };
        rows.push(crate::picker::entry(
            format!("✓ {label}"),
            format!("↵ {verb}"),
            Some(Step::Send(change(other.clone(), false), about.clone())),
        ));
    }
    if now.left_out() > 0 {
        rows.push(crate::picker::entry(
            format!("and {} more", now.left_out()),
            "",
            None,
        ));
    }
    let adds = issue_rows(state, at, q, &there, |other, title| {
        let label = if sub {
            format!("Add {} {title}", other.named(&at.repo))
        } else {
            format!("Blocked by {} {title}", other.named(&at.repo))
        };
        crate::picker::entry(
            label,
            "",
            Some(Step::Send(change(other, true), about.clone())),
        )
    });
    // What's typed first: it's what ↵ takes.
    if typed.is_some() {
        rows.splice(0..0, adds);
    } else {
        rows.extend(adds);
    }
    rows
}

fn category_rows(state: &State, repo: &RepoId, q: &str) -> Rows {
    let key = DataKey::Categories(repo.clone());
    let found = or_return!(listed::<Categories, _>(state, &key, "its categories"));
    let mut rows: Rows = (found.categories.iter())
        .filter(|c| fuzzy_score(q, &c.name).is_some())
        .map(|c| {
            let hint = match (&c.form, c.answerable) {
                (Some(_), true) => "Q&A · has a form",
                (Some(_), false) => "has a form",
                (None, true) => "Q&A",
                (None, false) => "",
            };
            let label = match c.description.trim() {
                "" => c.name.clone(),
                about => format!("{} · {about}", c.name),
            };
            let starting = Starting {
                repo: repo.clone(),
                repo_id: found.repo.clone(),
                category: c.id.clone(),
                name: c.name.clone(),
            };
            let text = form_text(c);
            crate::picker::entry(
                label,
                hint,
                Some(Step::Compose(
                    crate::compose::Target::NewDiscussion(starting),
                    text,
                )),
            )
        })
        .collect();
    if found.categories.is_empty() {
        rows.push(crate::picker::entry("It has no categories", "", None));
    }
    if found.categories.left_out() > 0 {
        let more = format!("and {} more categories", found.categories.left_out());
        rows.push(crate::picker::entry(more, "", None));
    }
    rows
}

/// What a new discussion in `c` starts with: its form's title and a
/// heading per field, as an issue form's.
fn form_text(c: &Category) -> String {
    let Some(form) = &c.form else { return String::new() };
    let file = format!("{}.yml", c.slug);
    let chooser = crate::create::templates::chooser(&[(file, form.clone())]);
    match chooser.templates.first() {
        Some(t) => crate::create::templates::join(&t.title, &t.body),
        None => String::new(),
    }
}

/// Keys this module's pickers handle themselves: in the sub-issues
/// picker, alt-↑ and alt-↓ move the selected one, and choosing keeps it
/// open. `None` leaves the key to the picker.
#[must_use]
pub fn picker_key(
    state: &mut State,
    key: KeyEvent,
    rows: &mut [(PaletteItem, Option<crate::picker::Choice>)],
) -> Option<Cmds> {
    let Some(Overlay::Picker(p)) = &mut state.overlay else { return None };
    let crate::picker::Kind::Manage(pick) = &p.kind else { return None };
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    match (key.code, pick) {
        (KeyCode::Up | KeyCode::Down, Pick::SubIssues { issue, id }) if alt => {
            let up = key.code == KeyCode::Up;
            let child = match rows.get(p.selected) {
                Some((
                    _,
                    Some(crate::picker::Choice::Step(Step::Send(
                        Change::Manage(Manage::SubIssue {
                            child, add: false, ..
                        }),
                        _,
                    ))),
                )) => Some(child.clone()),
                _ => None,
            };
            let (issue, id) = (issue.clone(), id.clone());
            Some(move_sub_issue(state, &issue, &id, child, up))
        }
        (KeyCode::Enter, pick) if pick.stays() => {
            let chosen = rows.get_mut(p.selected).and_then(|(_, c)| c.take());
            match chosen {
                Some(crate::picker::Choice::Step(step)) => Some(crate::act::take(state, Ok(step))),
                _ => Some(Cmds::new()),
            }
        }
        _ => None,
    }
}

/// Moves the sub-issue on picker row `selected` up or down, the selection
/// with it.
fn move_sub_issue(
    state: &mut State,
    at: &IssueAt,
    id: &NodeId,
    child: Option<IssueAt>,
    up: bool,
) -> Cmds {
    let Some(d) = issue(state, &at.repo, at.number) else { return Cmds::new() };
    let subs: Vec<IssueAt> = d.sub_issues.iter().map(linked).collect();
    let Some((selected, child)) = child.and_then(|c| Some((subs.iter().position(|s| *s == c)?, c)))
    else {
        return state.just_say("Choose one of its sub-issues (✓) to move");
    };
    let sibling = if up {
        selected.checked_sub(1).and_then(|i| subs.get(i))
    } else {
        subs.get(selected + 1)
    };
    let Some(sibling) = sibling.cloned() else {
        return state.just_say(if up {
            "It's the first already"
        } else {
            "It's the last already"
        });
    };
    if let Some(Overlay::Picker(p)) = &mut state.overlay {
        p.selected = if up {
            p.selected.saturating_sub(1)
        } else {
            p.selected + 1
        };
    }
    let change = Change::Manage(Manage::MoveSubIssue {
        parent: id.clone(),
        child,
        sibling,
        before: up,
    });
    let about = Subject::Issue(at.repo.clone(), at.number);
    crate::act::take(state, Ok(Step::Send(change, about)))
}

/// A change chosen in a confirmation that isn't simply sent: a revert or
/// a transfer, which answer with what they made, and a duplicate, which
/// is chosen first. `None` sends it.
#[must_use]
pub fn confirmed(state: &mut State, change: &Change, about: &Subject) -> Option<Cmds> {
    let Change::Manage(m) = change else { return None };
    let Some(Overlay::Ask(ask)) = &state.overlay else { return None };
    let work: work::Work = match (m, about) {
        (Manage::CloseAsDuplicate { issue, of: None }, Subject::Issue(repo, number)) => {
            let pick = Pick::Duplicate {
                issue: IssueAt {
                    repo: repo.clone(),
                    number: *number,
                },
                id: issue.clone(),
            };
            return Some(state.open_picker(crate::picker::Kind::Manage(pick)));
        }
        (Manage::Revert { pr: id }, Subject::Pr(pr)) => Revert {
            ask: ask.id,
            pr: pr.clone(),
            id: id.clone(),
        }
        .into(),
        (Manage::Transfer { issue, to, .. }, Subject::Issue(from, number)) => Transfer {
            ask: ask.id,
            from: IssueAt {
                repo: from.clone(),
                number: *number,
            },
            issue: issue.clone(),
            to: to.clone(),
        }
        .into(),
        _ => return None,
    };
    crate::forms::sending(state);
    Some(work::start(work))
}

/// After GitHub took a change: a branch made for an issue is offered to
/// check out in your clone.
pub fn after(state: &mut State, change: &Change) -> Cmds {
    let Change::Manage(Manage::LinkBranch { repo, name, .. }) = change else {
        return Cmds::new();
    };
    if let Some(None) = state.clone_of(repo) {
        return state.just_say(format!(
            "Made {name}; ghtui isn't running in a clone of {repo} to check it out"
        ));
    }
    if !state.may_prompt() {
        return state.just_say(format!(
            "Made {name}: use git switch in your clone to check it out"
        ));
    }
    let pick = Pick::Checkout {
        repo: repo.clone(),
        branch: name.clone(),
    };
    state.open_picker(crate::picker::Kind::Manage(pick))
}

// ---- a new discussion --------------------------------------------------------------

/// A new discussion being written: where, and in which category.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Starting {
    pub repo: RepoId,
    pub repo_id: NodeId,
    pub category: NodeId,
    /// The category's name.
    pub name: String,
}

impl Starting {
    /// The composer's title.
    pub fn title(&self) -> String {
        format!(
            "New discussion in {} ({}): its title on the first line, then its text",
            self.repo, self.name
        )
    }
}

/// ctrl-s in the composer: starts the discussion.
pub fn start(state: &mut State, s: &Starting, text: &str) -> Cmds {
    let (title, body) = crate::create::templates::split(text);
    let Some(Overlay::Compose(c)) = &mut state.overlay else { return Cmds::new() };
    if title.is_empty() {
        c.sent.fail("Write its title on the first line".into());
        return Cmds::new();
    }
    if body.trim().is_empty() {
        c.sent.fail("Write its text below the title".into());
        return Cmds::new();
    }
    c.sent.start();
    work::start(Start {
        repo: s.repo.clone(),
        repo_id: s.repo_id.clone(),
        category: s.category.clone(),
        title,
        body,
    })
}

// ---- work in the background --------------------------------------------------------

/// Reverting a merged pull request: GitHub opens a pull request that
/// does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Revert {
    pub ask: u64,
    pub pr: PrRef,
    pub id: NodeId,
}

/// Moving an issue to another repository of its owner's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transfer {
    pub ask: u64,
    pub from: IssueAt,
    pub issue: NodeId,
    pub to: NodeId,
}

/// Starting a discussion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Start {
    pub repo: RepoId,
    pub repo_id: NodeId,
    pub category: NodeId,
    pub title: String,
    pub body: String,
}

/// Its pull request opens.
impl Job for Revert {
    type Out = u64;

    async fn run(&self, cx: &Cx) -> Result<u64, Failure> {
        Ok(cx.gh.revert(&self.id).await?)
    }

    fn done(self, state: &mut State, result: Result<u64, Failure>) -> Cmds {
        let number = or_return!(result, |why| {
            refused(state, self.ask, format!("GitHub refused the revert: {why}"))
        });
        state.info(format!("Opened #{number}, which reverts {}", self.pr));
        if !close_confirm(state, self.ask) {
            return Cmds::new();
        }
        let made = PrRef {
            repo: self.pr.repo,
            number,
        };
        state.push(Route::pr(made))
    }
}

/// Its page, if it's on screen, moves with it.
impl Job for Transfer {
    type Out = IssueAt;

    async fn run(&self, cx: &Cx) -> Result<IssueAt, Failure> {
        Ok(cx.gh.transfer(&self.issue, &self.to).await?)
    }

    fn done(self, state: &mut State, result: Result<IssueAt, Failure>) -> Cmds {
        let to = or_return!(result, |why| {
            refused(
                state,
                self.ask,
                format!("GitHub refused the transfer: {why}"),
            )
        });
        let from = self.from;
        state.info(format!("Moved {from} to {to}"));
        let here = Route::issue(from.repo, from.number);
        let there = Route::issue(to.repo, to.number);
        if close_confirm(state, self.ask) && state.route() == Some(&here) {
            state.replace(there, true, None)
        } else {
            Cmds::new()
        }
    }
}

/// The new discussion opens.
impl Job for Start {
    type Out = u64;

    async fn run(&self, cx: &Cx) -> Result<u64, Failure> {
        let made = (cx.gh).start_discussion(&self.repo_id, &self.category, &self.title, &self.body);
        Ok(made.await?)
    }

    fn done(self, state: &mut State, result: Result<u64, Failure>) -> Cmds {
        let number = or_return!(result, |why| {
            let text = format!("GitHub didn't start the discussion: {why}");
            match &mut state.overlay {
                Some(Overlay::Compose(c)) => c.sent.fail(text),
                _ => state.error(text),
            }
            Cmds::new()
        });
        if let Some(Overlay::Compose(c)) = &state.overlay
            && let crate::compose::Target::NewDiscussion(_) = c.target
        {
            state.overlay = None;
        }
        state.info(format!("Started discussion #{number}"));
        state.push(Route::Discussions(discussions::Discussion {
            of: DiscussionsOf::Repo(self.repo),
            number,
        }))
    }
}

fn close_confirm(state: &mut State, id: u64) -> bool {
    if matches!(&state.overlay, Some(Overlay::Ask(c)) if c.id == id) {
        state.overlay = None;
    }
    state.overlay.is_none()
}

/// Says why GitHub refused, in the confirmation that asked when it's
/// still open.
fn refused(state: &mut State, id: u64, text: String) -> Cmds {
    match &mut state.overlay {
        Some(Overlay::Ask(c)) if c.id == id => c.sent.fail(text),
        _ => state.error(text),
    }
    Cmds::new()
}

/// The issue a link names.
fn linked(l: &crate::api::timeline::Linked) -> IssueAt {
    IssueAt {
        repo: l.repo.clone(),
        number: l.number,
    }
}

/// `,x` on a discussion: close it with one of GitHub's reasons, or reopen
/// it, once it's loaded.
pub(crate) fn discussion_close(
    state: &State,
    of: &DiscussionsOf,
    number: u64,
) -> Result<crate::act::Plan, String> {
    let Some(d) = discussion(state, of, number) else {
        return Ok(crate::act::Plan::Load);
    };
    let id = d.id.clone();
    match d.closed {
        None if !d.can_close => Err(crate::act::CANT_CLOSE.into()),
        None => {
            let choices = (DiscussionReason::ALL.into_iter())
                .map(|reason| {
                    let change = Change::Manage(Manage::CloseDiscussion {
                        discussion: id.clone(),
                        reason,
                    });
                    (format!("Close as {}", reason.said()), change)
                })
                .collect();
            let title = format!("Close “{}”?", d.title);
            Ok(crate::act::Plan::Ask(title, Vec::new(), choices))
        }
        Some(_) if !d.can_reopen => Err(crate::act::CANT_REOPEN.into()),
        Some(_) => {
            let reopen = Change::Manage(Manage::ReopenDiscussion { discussion: id });
            let title = format!("Reopen “{}”?", d.title);
            Ok(crate::act::Plan::Ask(
                title,
                Vec::new(),
                vec![("Reopen".into(), reopen)],
            ))
        }
    }
}

// ---- what changes say ------------------------------------------------------------

pub(crate) fn spec(m: &Manage) -> crate::act::Spec {
    use crate::act::Spec;
    const CONTENTS: &str = "Contents: write";
    const PR: &str = "Pull requests: write";
    const DISCUSS: &str = "Discussions: write";
    const ISSUE_PR: &str = "Issues or Pull requests: write";
    match m {
        Manage::DeleteBranch { branch, .. } => Spec::new(
            "Deleting the branch",
            "deleting the branch",
            format!("Deleted {branch}"),
            CONTENTS,
        ),
        Manage::RestoreBranch { branch, .. } => Spec::new(
            "Restoring the branch",
            "restoring the branch",
            format!("Restored {branch}"),
            CONTENTS,
        ),
        Manage::ConvertToDraft { .. } => Spec::new(
            "Converting it to a draft",
            "converting it to a draft",
            "Converted to a draft",
            PR,
        ),
        Manage::ChangeBase { base, .. } => Spec::new(
            "Changing the base",
            "changing the base",
            format!("Its base is {base}"),
            PR,
        ),
        Manage::Lock {
            reason: Some(reason),
            ..
        } => Spec::new(
            "Locking the conversation",
            "locking it",
            format!(
                "Locked as {}: only collaborators can comment",
                reason.said()
            ),
            ISSUE_PR,
        ),
        Manage::Lock { .. } => Spec::new(
            "Locking the conversation",
            "locking it",
            "Locked: only collaborators can comment",
            ISSUE_PR,
        ),
        Manage::Unlock { .. } => Spec::new(
            "Unlocking the conversation",
            "unlocking it",
            "Unlocked",
            ISSUE_PR,
        ),
        Manage::Pin { on: true, .. } => Spec::new("Pinning it", "pinning it", "Pinned", ISSUE_PR),
        Manage::Pin { .. } => Spec::new("Unpinning it", "unpinning it", "Unpinned", ISSUE_PR),
        Manage::Hide { reason, .. } => Spec::new(
            "Hiding the comment",
            "hiding the comment",
            format!("Hidden as {}", reason.said()),
            ISSUE_PR,
        ),
        Manage::Unhide { .. } => Spec::new(
            "Unhiding the comment",
            "unhiding the comment",
            "Unhidden",
            ISSUE_PR,
        ),
        Manage::CloseAsDuplicate { of: Some(of), .. } => Spec::new(
            "Closing",
            "closing it",
            format!("Closed as a duplicate of {of}"),
            ISSUE_PR,
        ),
        Manage::CloseAsDuplicate { .. } => {
            Spec::new("Closing", "closing it", "Closed as a duplicate", ISSUE_PR)
        }
        Manage::CloseDiscussion { reason, .. } => Spec::new(
            "Closing",
            "closing it",
            format!("Closed as {}", reason.said()),
            DISCUSS,
        ),
        Manage::ReopenDiscussion { .. } => {
            Spec::new("Reopening", "reopening it", "Reopened", DISCUSS)
        }
        Manage::Revert { .. } => Spec::new("Reverting it", "the revert", "Reverted", CONTENTS),
        Manage::Transfer { repo, .. } => Spec::new(
            "Transferring it",
            "the transfer",
            format!("Transferred to {repo}"),
            ISSUE_PR,
        ),
        Manage::SubIssue {
            child, add: true, ..
        } => Spec::new(
            "Adding the sub-issue",
            "adding the sub-issue",
            format!("Added {child} as a sub-issue"),
            ISSUE_PR,
        ),
        Manage::SubIssue { child, .. } => Spec::new(
            "Removing the sub-issue",
            "removing the sub-issue",
            format!("Removed {child} from the sub-issues"),
            ISSUE_PR,
        ),
        Manage::MoveSubIssue { child, .. } => Spec::new(
            "Moving the sub-issue",
            "moving the sub-issue",
            format!("Moved {child}"),
            ISSUE_PR,
        ),
        Manage::BlockedBy { by, add: true, .. } => Spec::new(
            "Marking it blocked",
            "changing what blocks it",
            format!("Blocked by {by}"),
            ISSUE_PR,
        ),
        Manage::BlockedBy { by, .. } => Spec::new(
            "Marking it no longer blocked",
            "changing what blocks it",
            format!("No longer blocked by {by}"),
            ISSUE_PR,
        ),
        Manage::LinkBranch { name, .. } => Spec::new(
            "Creating the branch",
            "creating the branch",
            format!("Created {name}"),
            CONTENTS,
        ),
    }
}
