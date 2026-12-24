//! Writing in a discussion, from its page: a comment (an answer, in a
//! category that takes them) or a reply in a comment's thread, editing or
//! deleting one, reacting, and marking the answer. What a key does is
//! decided here, by the comment selected (the post, a comment or a
//! reply); each change goes to GitHub as a [`Change::Discussion`] (or, a
//! reaction, [`Edit::React`]), and the page follows GitHub until it shows
//! it ([`shows`], asked by [`crate::act::follow`]).

use crate::api::browse::{Comment, DiscussionComment, DiscussionDetail, DiscussionsOf};
use crate::api::change::Change;
use crate::api::discussion::Discuss;
use crate::api::edit::Editable;
use crate::api::model::NodeId;
use crate::route::{Route, discussions};

use crate::act::{By, Step, Subject};
use crate::compose;
use crate::data::DataKey;
use crate::edit::Choosing;
use crate::keymap::Action;
use crate::nav::Doable;
use crate::state::{Cmds, State};
use crate::ui::page::Link;

/// The actions a discussion's page takes as its own.
pub const ACTIONS: [Action; 6] = [
    Action::Comment,
    Action::QuoteReply,
    Action::React,
    Action::MarkAnswer,
    Action::EditComment,
    Action::DeleteComment,
];

/// What the composer writes in a discussion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Writing {
    pub of: DiscussionsOf,
    pub number: u64,
    pub writes: Writes,
    /// The composer's title: "Reply to hubot".
    pub title: String,
    /// The comment it's about: a reply goes under it,
    /// an edit in its place.
    pub at: Option<NodeId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Writes {
    /// A comment on the discussion, or a reply in `reply_to`'s thread.
    Comment {
        discussion: NodeId,
        reply_to: Option<NodeId>,
    },
    /// New text for the post (`post`) or a comment.
    Edit { id: NodeId, post: bool },
}

impl Writing {
    /// Where the composer goes: in place of the comment `at` names, or
    /// under it (`true`); without one, the box to write in.
    pub fn place(&self) -> (Option<&NodeId>, bool) {
        let under = matches!(self.writes, Writes::Comment { .. });
        (self.at.as_ref(), under)
    }

    /// What `ctrl-s` does, for the composer's hint.
    pub fn save(&self) -> &'static str {
        match self.writes {
            Writes::Comment { reply_to: None, .. } => "post comment",
            Writes::Comment { .. } => "post reply",
            Writes::Edit { .. } => "save",
        }
    }
}

/// Sends what the composer wrote.
pub fn send(w: &Writing, body: String) -> Cmds {
    let change = match &w.writes {
        Writes::Comment {
            discussion,
            reply_to,
        } => Discuss::Comment {
            discussion: discussion.clone(),
            reply_to: reply_to.clone(),
            body,
        },
        Writes::Edit { id, post } => Discuss::Edit {
            id: id.clone(),
            post: *post,
            body,
        },
    };
    let about = Subject::Discussion(w.of.clone(), w.number);
    crate::act::send(Change::Discussion(change), By::Edit(about)).into()
}

/// The discussion on screen, as loaded, and the comment selected.
struct Here<'a> {
    of: &'a DiscussionsOf,
    number: u64,
    d: Option<&'a DiscussionDetail>,
    /// The selected comment's row.
    selected: Option<&'a Link>,
}

fn here(state: &State) -> Option<Here<'_>> {
    let p = state.screen().page()?;
    let Route::Discussions(discussions::Discussion { of, number }) = &p.route else {
        return None;
    };
    let d = state.picked::<DiscussionDetail>(&DataKey::Discussion(of.clone(), *number));
    let selected = p
        .selected_link()
        .filter(|l| matches!(l, Link::Quote { .. }));
    Some(Here {
        of,
        number: *number,
        d,
        selected,
    })
}

/// What discussions add: their own actions on a discussion's pages.
pub const FEATURE: crate::features::Feature = crate::features::Feature {
    takes,
    act,
    offers: doables,
    ..crate::features::Feature::NONE
};

/// Whether `action` is the discussion's on screen to do.
fn takes(state: &State, action: Action) -> bool {
    ACTIONS.contains(&action) && here(state).is_some()
}

/// What's selected in a discussion.
enum Spot<'a> {
    Post,
    Comment(&'a DiscussionComment),
    /// A reply, in its comment's thread.
    Reply(&'a DiscussionComment, &'a Comment),
}

/// The post, comment or reply named by its row.
fn spot<'a>(d: &'a DiscussionDetail, link: &Link) -> Option<Spot<'a>> {
    let Link::Quote { id: Some(id), .. } = link else { return None };
    let is = |c: &Comment| c.editable.as_ref().is_some_and(|e| e.id == *id);
    if d.id == *id {
        return Some(Spot::Post);
    }
    let comments = d.answer.as_deref().into_iter().chain(&d.comments);
    for c in comments {
        if is(&c.comment) {
            return Some(Spot::Comment(c));
        }
        if let Some(r) = c.replies.iter().find(|r| is(r)) {
            return Some(Spot::Reply(c, r));
        }
    }
    None
}

impl Spot<'_> {
    fn comment(&self) -> Option<&Comment> {
        match self {
            Spot::Post => None,
            Spot::Comment(c) => Some(&c.comment),
            Spot::Reply(_, r) => Some(r),
        }
    }

    /// The thread a reply to it goes in: its own, or its comment's.
    fn thread(&self) -> Option<&DiscussionComment> {
        match self {
            Spot::Post => None,
            Spot::Comment(c) | Spot::Reply(c, _) => Some(c),
        }
    }

    fn name(&self, d: &DiscussionDetail) -> String {
        match self.comment() {
            None => "the post".to_owned(),
            Some(c) if c.author == d.author && matches!(self, Spot::Reply(..)) => {
                format!("{}'s reply", c.author)
            }
            Some(c) => format!("{}'s comment", c.author),
        }
    }
}

fn editable(c: &Comment) -> Result<&Editable, String> {
    c.editable
        .as_ref()
        .ok_or_else(|| "GitHub didn't say what you may do with it".to_owned())
}

fn plan(state: &State, h: &Here<'_>, action: Action) -> Result<Step, String> {
    let d = h.d.ok_or("The discussion hasn't loaded yet")?;
    let about = Subject::Discussion(h.of.clone(), h.number);
    let send = |d| Ok(Step::Send(Change::Discussion(d), about.clone()));
    let selected = h
        .selected
        .map(|s| spot(d, s).ok_or("GitHub didn't identify that comment"))
        .transpose()?;
    let next = state.first_key(Action::Down);
    let select = || format!("Select a comment first: {next} goes comment by comment");
    if matches!(action, Action::EditComment | Action::React)
        && selected.is_none()
        && state.screen().page().is_some_and(|p| p.selected.is_some())
    {
        return Err(select());
    }
    let write = |writes, title: String, at: Option<NodeId>, text| {
        let writing = Writing {
            of: h.of.clone(),
            number: h.number,
            writes,
            title,
            at,
        };
        Step::Compose(compose::Target::Discussion(writing), text)
    };
    match action {
        Action::Comment | Action::QuoteReply => {
            let quoted = match (action, &selected) {
                (Action::QuoteReply, None) => return Err(select()),
                (Action::QuoteReply, Some(s)) => {
                    let (author, body) = match s.comment() {
                        Some(c) => (&c.author, &c.body),
                        None => (&d.author, &d.body),
                    };
                    let lines: String = body.trim().lines().map(|l| format!("> {l}\n")).collect();
                    format!("> @{author} wrote:\n{lines}\n")
                }
                _ => String::new(),
            };
            let thread = selected.as_ref().and_then(|s| Some((s, s.thread()?)));
            let (reply_to, title, at) = match thread {
                Some((s, thread)) => {
                    let id = editable(&thread.comment)?.id.clone();
                    let replied = s.comment().map_or("", |c| c.author.as_str());
                    let at = s
                        .comment()
                        .and_then(|c| c.editable.as_ref())
                        .map(|e| e.id.clone());
                    (Some(id), format!("Reply to {replied}"), at)
                }
                None => {
                    let what = if d.answerable { "Answer" } else { "Comment" };
                    (None, format!("{what} on “{}”", d.title), None)
                }
            };
            let writes = Writes::Comment {
                discussion: d.id.clone(),
                reply_to,
            };
            Ok(write(writes, title, at, quoted))
        }
        Action::React => {
            let target = match selected.as_ref().and_then(Spot::comment) {
                Some(c) => editable(c)?,
                None => &d.editable,
            };
            if !target.can_react {
                return Err("GitHub doesn't let you react to it".into());
            }
            let choosing = Choosing::React {
                about,
                target: target.clone(),
            };
            Ok(Step::Pick(crate::picker::Kind::Edit(choosing)))
        }
        Action::MarkAnswer => {
            let s = selected.ok_or_else(select)?;
            let c = match s {
                Spot::Comment(c) => c,
                Spot::Post => {
                    return Err("The post can't be its own answer: select a comment".into());
                }
                Spot::Reply(..) => {
                    return Err("A reply can't be the answer, only a comment".into());
                }
            };
            if !d.answerable {
                return Err(format!(
                    "{} doesn't take answers: only a Q&A category's discussions have one",
                    d.category
                ));
            }
            let comment = editable(&c.comment)?.id.clone();
            let (can, verb) = if c.answer {
                (c.can_unmark, "unmark")
            } else {
                (c.can_mark, "mark")
            };
            if !can {
                return Err(format!(
                    "GitHub doesn't let you {verb} the answer: that takes the discussion's author or triage access"
                ));
            }
            send(Discuss::Answer {
                comment,
                on: !c.answer,
            })
        }
        Action::EditComment => {
            let s = selected.unwrap_or(Spot::Post);
            let name = s.name(d);
            let (id, post, body, can) = match s.comment() {
                Some(c) => {
                    let e = editable(c)?;
                    (&e.id, false, &c.body, e.can_update)
                }
                None => (&d.id, true, &d.body, d.editable.can_update),
            };
            if !can {
                return Err(format!(
                    "GitHub doesn't let you edit {name}: it takes its author or write access"
                ));
            }
            let writes = Writes::Edit {
                id: id.clone(),
                post,
            };
            Ok(write(
                writes,
                format!("Edit {name}"),
                Some(id.clone()),
                body.clone(),
            ))
        }
        Action::DeleteComment => {
            let s = selected.ok_or_else(select)?;
            let Some(c) = s.comment() else {
                return Err(
                    "The discussion itself isn't deleted here: o opens it on GitHub".into(),
                );
            };
            let e = editable(c)?;
            let name = s.name(d);
            if !e.can_delete {
                return Err(format!(
                    "GitHub doesn't let you delete {name}: it takes its author or write access"
                ));
            }
            let mut facts = Vec::new();
            if let Some(line) = c.body.lines().find(|l| !l.trim().is_empty()) {
                let line = crate::ui::text::truncate(line.trim(), 60);
                facts.push((format!("“{line}”"), false));
            }
            if let Spot::Comment(c) = s
                && !c.replies.is_empty()
            {
                facts.push(("Its replies go with it".to_owned(), true));
            }
            facts.push(("Deleting it can't be undone".to_owned(), true));
            let delete = Change::Discussion(Discuss::Delete { id: e.id.clone() });
            Ok(Step::Ask(Box::new(crate::act::confirm(
                action,
                about,
                format!("Delete {name}?"),
                facts,
                vec![("Delete".into(), delete)],
            ))))
        }
        _ => Err(action.not_here()),
    }
}

/// Runs one of [`ACTIONS`] on the discussion on screen.
pub fn act(state: &mut State, action: Action) -> Cmds {
    let Some(h) = here(state) else { return state.just_say(action.not_here()) };
    crate::act::take(state, plan(state, &h, action))
}

/// The menu's rows on a discussion's page.
pub fn doables(state: &State, out: &mut Vec<Doable>) {
    let Some(h) = here(state) else { return };
    let answerable = h.d.is_some_and(|d| d.answerable);
    let replying = h.selected.is_some_and(|s| {
        h.d.and_then(|d| spot(d, s))
            .is_some_and(|s| !matches!(s, Spot::Post))
    });
    let comment = match (replying, answerable) {
        (true, _) => "Reply in the comment's thread",
        (false, true) => "Write an answer",
        (false, false) => "Write a comment",
    };
    let rows = [
        (Action::Comment, "This page", comment, "comment"),
        (
            Action::QuoteReply,
            "This page",
            "Reply quoting the selected comment",
            "",
        ),
        (Action::EditComment, "Edit", "Edit the comment or post", ""),
        (Action::DeleteComment, "Edit", "Delete the comment", ""),
        (Action::React, "Edit", "React to the comment or post", ""),
        (
            Action::MarkAnswer,
            "Change",
            "Mark or unmark the answer",
            "answer",
        ),
    ];
    for (action, section, label, short) in rows {
        if action == Action::MarkAnswer && !answerable {
            continue;
        }
        let why = plan(state, &h, action).err();
        out.push(crate::nav::row(section, action, label, short, why));
    }
}

/// What a change is doing while it's sent, and what it is, for "GitHub
/// refused …".
pub fn said(change: &Discuss) -> (&'static str, &'static str) {
    match change {
        Discuss::Comment { reply_to: None, .. } => ("Posting", "the comment"),
        Discuss::Comment { .. } => ("Posting", "the reply"),
        Discuss::Edit { .. } => ("Saving", "the edit"),
        Discuss::Delete { .. } => ("Deleting it", "deleting it"),
        Discuss::Answer { on: true, .. } => ("Marking the answer", "marking the answer"),
        Discuss::Answer { .. } => ("Unmarking the answer", "unmarking the answer"),
    }
}

/// What a change did, once GitHub said so.
pub fn done(change: &Discuss) -> &'static str {
    match change {
        Discuss::Comment { reply_to: None, .. } => "Comment posted",
        Discuss::Comment { .. } => "Reply posted",
        Discuss::Edit { .. } => "Saved",
        Discuss::Delete { .. } => "Deleted",
        Discuss::Answer { on: true, .. } => "Marked as the answer",
        Discuss::Answer { .. } => "No longer the answer",
    }
}
