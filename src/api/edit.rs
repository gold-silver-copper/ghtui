//! Editing what's already on GitHub: comments and descriptions, titles,
//! reactions, and an issue's or pull request's sidebar (labels,
//! assignees, reviewers, milestone, an issue's type). Each edit is an [`Edit`], sent as a
//! [`Change::Edit`](crate::api::change::Change::Edit) by [`GitHub::edit`].

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::api::browse::wire::Counted;
use crate::api::client::{ApiError, GitHub};
use crate::api::model::{Capped, NodeId, RepoId};
use crate::api::queries::Total;
use crate::api::raw;

words! {
    /// One of GitHub's eight reactions, in the order GitHub shows them.
    #[derive(serde::Serialize, serde::Deserialize, Hash)]
    #[serde(rename_all = "SCREAMING_SNAKE_CASE")]
    pub enum ReactionContent {
        pub fn emoji,
        /// Its name, as GitHub's reaction picker labels it.
        pub fn label,
    }
    ThumbsUp   "👍" "+1";
    ThumbsDown "👎" "-1";
    Laugh      "😄" "Laugh";
    Hooray     "🎉" "Hooray";
    Confused   "😕" "Confused";
    Heart      "❤"  "Heart";
    Rocket     "🚀" "Rocket";
    Eyes       "👀" "Eyes";
}

/// How many reacted with one reaction, and whether you're one of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reaction {
    pub content: ReactionContent,
    pub count: u64,
    pub mine: bool,
}

/// A comment or a description on GitHub: what edits name it by, what
/// GitHub lets you do to it, and the reactions under it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Editable {
    pub id: NodeId,
    pub can_update: bool,
    pub can_delete: bool,
    pub can_react: bool,
    /// The reactions anyone gave, in GitHub's order.
    pub reactions: Vec<Reaction>,
}

impl Editable {
    /// Whether you gave `content`.
    pub fn reacted(&self, content: ReactionContent) -> bool {
        self.reactions
            .iter()
            .any(|r| r.content == content && r.mine)
    }
}

/// What GitHub lets you change in an issue's or pull request's sidebar.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SidebarPermits {
    pub labels: bool,
    pub assignees: bool,
    pub milestone: bool,
    /// A pull request's: asking for reviews.
    pub reviewers: bool,
}

/// A label, a person, a team or a milestone: its node ID, and the name
/// it goes by (a label's name, a login, `org/team`, a title).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Named {
    pub id: NodeId,
    #[serde(alias = "login", alias = "title", alias = "combinedSlug")]
    pub name: String,
}

/// What a comment or a description is, which decides how it's edited.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Written {
    /// An issue's description.
    Issue,
    /// A pull request's description.
    Pr,
    IssueComment,
    /// A comment in a review thread.
    ReviewComment,
    /// A review's summary; deleting one throws away your pending review.
    Review,
}

/// An edit to something already on GitHub.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Edit {
    /// New text for a comment or a description.
    Body {
        of: Written,
        id: NodeId,
        body: String,
    },
    /// Delete a comment (an issue comment or a review comment).
    Delete { of: Written, id: NodeId },
    /// A new title for an issue (`pr: false`) or a pull request.
    Title { pr: bool, id: NodeId, title: String },
    /// Give your reaction (`on`), or take it back.
    React {
        subject: NodeId,
        content: ReactionContent,
        on: bool,
    },
    Labels {
        subject: NodeId,
        add: Vec<Named>,
        remove: Vec<Named>,
    },
    Assignees {
        subject: NodeId,
        add: Vec<Named>,
        remove: Vec<Named>,
    },
    /// Ask exactly these for a review: anyone asked before and left out
    /// is no longer asked.
    Reviewers {
        pr: NodeId,
        users: Vec<Named>,
        teams: Vec<Named>,
        bots: Vec<Named>,
    },
    /// Set (or, with `None`, clear) an issue's or pull request's milestone.
    Milestone {
        pr: bool,
        id: NodeId,
        milestone: Option<Named>,
    },
    /// Set (or, with `None`, clear) an issue's type.
    IssueType {
        issue: NodeId,
        issue_type: Option<Named>,
    },
}

/// An issue's or pull request's sidebar as it is, with the node IDs
/// edits need, and what its repository offers to put there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sidebar {
    pub labels: Capped<Named>,
    pub assignees: Capped<Named>,
    pub milestone: Option<Named>,
    /// Who a pull request asks for a review; empty for an issue.
    pub requested: Requested,
    /// Its author, whom GitHub won't ask to review their own.
    pub author: Option<String>,
    /// The repository's labels.
    pub all_labels: Capped<Named>,
    /// Who can be assigned (and asked for a review).
    pub users: Capped<Named>,
    /// Its open milestones.
    pub milestones: Capped<Named>,
    /// A pull request's organization's teams, or why GitHub didn't list
    /// them (a token that can't read the organization); `None` for an
    /// issue, or a user's repository.
    pub teams: Option<Result<Capped<Named>, String>>,
    /// An issue's type.
    pub issue_type: Option<Named>,
    /// The types its repository's issues may have (those turned on): none
    /// for a pull request, or where the owner has none.
    pub issue_types: Capped<Named>,
}

/// The reviewers a pull request asks, by kind.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Requested {
    pub users: Vec<Named>,
    pub teams: Vec<Named>,
    pub bots: Vec<Named>,
    /// Requests GitHub has that aren't here.
    pub left_out: u64,
}

/// The node IDs of `list`.
fn ids(list: &[Named]) -> Vec<&NodeId> {
    list.iter().map(|n| &n.id).collect()
}

impl GitHub {
    /// Makes `edit` on GitHub.
    pub async fn edit(&self, edit: &Edit) -> Result<(), ApiError> {
        match edit {
            Edit::Body { of, id, body } => {
                let q = match of {
                    Written::Issue => raw::UPDATE_ISSUE_BODY,
                    Written::Pr => raw::UPDATE_PR_BODY,
                    Written::IssueComment => raw::UPDATE_ISSUE_COMMENT,
                    Written::ReviewComment => raw::UPDATE_REVIEW_COMMENT,
                    Written::Review => raw::UPDATE_REVIEW,
                };
                self.mutate_json(q, json!({ "id": id, "body": body })).await
            }
            Edit::Delete { of, id } => {
                let q = match of {
                    Written::ReviewComment => raw::DELETE_REVIEW_COMMENT,
                    Written::Review => raw::DELETE_REVIEW,
                    _ => raw::DELETE_ISSUE_COMMENT,
                };
                self.mutate_id(q, id).await
            }
            Edit::Title { pr, id, title } => {
                let q = if *pr {
                    raw::UPDATE_PR_TITLE
                } else {
                    raw::UPDATE_ISSUE_TITLE
                };
                self.mutate_json(q, json!({ "id": id, "title": title }))
                    .await
            }
            Edit::React {
                subject,
                content,
                on,
            } => {
                let q = if *on {
                    raw::ADD_REACTION
                } else {
                    raw::REMOVE_REACTION
                };
                self.mutate_json(q, json!({ "subject": subject, "content": content }))
                    .await
            }
            Edit::Labels {
                subject,
                add,
                remove,
            } => {
                self.add_remove(raw::ADD_LABELS, raw::REMOVE_LABELS, subject, add, remove)
                    .await
            }
            Edit::Assignees {
                subject,
                add,
                remove,
            } => {
                self.add_remove(
                    raw::ADD_ASSIGNEES,
                    raw::REMOVE_ASSIGNEES,
                    subject,
                    add,
                    remove,
                )
                .await
            }
            Edit::Reviewers {
                pr,
                users,
                teams,
                bots,
            } => {
                self.mutate_json(
                    raw::REQUEST_REVIEWS,
                    json!({
                        "pr": pr,
                        "users": ids(users),
                        "teams": ids(teams),
                        "bots": ids(bots),
                    }),
                )
                .await
            }
            Edit::Milestone { pr, id, milestone } => {
                let q = if *pr {
                    raw::SET_PR_MILESTONE
                } else {
                    raw::SET_ISSUE_MILESTONE
                };
                let milestone = milestone.as_ref().map(|m| &m.id);
                self.mutate_json(q, json!({ "id": id, "milestone": milestone }))
                    .await
            }
            Edit::IssueType { issue, issue_type } => {
                let issue_type = issue_type.as_ref().map(|t| &t.id);
                self.mutate_json(
                    raw::SET_ISSUE_TYPE,
                    json!({ "issue": issue, "issueType": issue_type }),
                )
                .await
            }
        }
    }

    /// Adds `add` to what `subject` has with `add_q`, and takes `remove`
    /// off with `remove_q`; an empty list sends nothing.
    async fn add_remove(
        &self,
        add_q: &str,
        remove_q: &str,
        subject: &NodeId,
        add: &[Named],
        remove: &[Named],
    ) -> Result<(), ApiError> {
        if !add.is_empty() {
            self.mutate_json(add_q, json!({ "subject": subject, "ids": ids(add) }))
                .await?;
        }
        if !remove.is_empty() {
            self.mutate_json(remove_q, json!({ "subject": subject, "ids": ids(remove) }))
                .await?;
        }
        Ok(())
    }

    /// Issue or pull request `number`'s sidebar, and what its repository
    /// offers to put there. Not cached: it's read when a picker opens.
    pub async fn sidebar(&self, repo: &RepoId, number: u64) -> Result<Sidebar, ApiError> {
        let subject = format!("{repo}#{number}");
        let vars = json!({ "owner": repo.owner, "name": repo.name, "number": number });
        let wire: wire_sidebar::Repo = self
            .graphql_json(raw::SIDEBAR, vars, &subject, "/repository")
            .await?;
        let (mut sidebar, org) = wire.into_sidebar().ok_or(ApiError::NotFound(subject))?;
        // Asked apart: a token that can't read the organization fails
        // only this.
        if let Some(org) = org {
            let teams = self
                .graphql_json::<Counted<Named>>(
                    raw::ORG_TEAMS,
                    json!({ "org": org }),
                    &org,
                    "/organization/teams",
                )
                .await
                .map(|t| t.into_capped(|n| n))
                .map_err(|err| err.to_string());
            sidebar.teams = Some(teams);
        }
        Ok(sidebar)
    }
}

// ---- reactions and permissions, as pages read them ---------------------------

#[derive(serde::Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct WireReactionGroup {
    pub content: ReactionContent,
    pub viewer_has_reacted: bool,
    pub reactors: Total,
}

/// Shared GraphQL fields for anything that can be edited or reacted to.
#[derive(serde::Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct WireEditable {
    pub id: NodeId,
    pub viewer_can_update: bool,
    #[serde(default)]
    pub viewer_can_delete: bool,
    pub viewer_can_react: bool,
    pub reaction_groups: Option<Vec<WireReactionGroup>>,
}

impl WireEditable {
    pub(crate) fn into_editable(self) -> Editable {
        Editable {
            id: self.id,
            can_update: self.viewer_can_update,
            can_delete: self.viewer_can_delete,
            can_react: self.viewer_can_react,
            reactions: reactions(self.reaction_groups),
        }
    }
}

/// The reactions anyone gave, from GitHub's groups (which list all eight).
pub(crate) fn reactions(groups: Option<Vec<WireReactionGroup>>) -> Vec<Reaction> {
    (groups.into_iter().flatten())
        .map(|g| Reaction {
            content: g.content,
            count: g.reactors.total_count,
            mine: g.viewer_has_reacted,
        })
        .filter(|r| r.count > 0 || r.mine)
        .collect()
}

// ---- the sidebar --------------------------------------------------------------

mod wire_sidebar {
    use serde::Deserialize;

    use super::{Named, Requested, Sidebar};
    use crate::api::browse::wire::Counted;
    use crate::api::model::{Capped, NodeId};
    use crate::api::queries::Actor;

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct IssueTypeOption {
        pub id: NodeId,
        pub name: String,
        pub is_enabled: bool,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct Request {
        pub requested_reviewer: Option<Reviewer>,
    }

    #[derive(Deserialize)]
    #[serde(tag = "__typename")]
    pub enum Reviewer {
        User(Named),
        Bot(Named),
        Team(Named),
        #[serde(other)]
        Other,
    }

    #[derive(Deserialize)]
    #[serde(tag = "__typename")]
    pub enum Subject {
        #[serde(rename_all = "camelCase")]
        Issue {
            labels: Option<Counted<Named>>,
            assignees: Counted<Named>,
            milestone: Option<Named>,
            issue_type: Option<Named>,
        },
        #[serde(rename_all = "camelCase")]
        PullRequest {
            labels: Option<Counted<Named>>,
            assignees: Counted<Named>,
            milestone: Option<Named>,
            review_requests: Option<Counted<Request>>,
            author: Option<Actor>,
        },
        #[serde(other)]
        Other,
    }

    #[derive(Deserialize)]
    #[serde(tag = "__typename")]
    pub enum Owner {
        Organization {
            login: String,
        },
        #[serde(other)]
        Other,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct Repo {
        pub issue_or_pull_request: Option<Subject>,
        pub labels: Option<Counted<Named>>,
        pub assignable_users: Counted<Named>,
        pub milestones: Option<Counted<Named>>,
        pub issue_types: Option<Counted<IssueTypeOption>>,
        pub owner: Owner,
    }

    fn named_list(list: Option<Counted<Named>>) -> Capped<Named> {
        list.map_or_else(Capped::default, |l| l.into_capped(|n| n))
    }

    impl Repo {
        pub fn into_sidebar(self) -> Option<(Sidebar, Option<String>)> {
            let (labels, assignees, milestone, requests, author, issue_type) =
                match self.issue_or_pull_request? {
                    Subject::Issue {
                        labels,
                        assignees,
                        milestone,
                        issue_type,
                    } => (labels, assignees, milestone, None, None, issue_type),
                    Subject::PullRequest {
                        labels,
                        assignees,
                        milestone,
                        review_requests,
                        author,
                    } => (
                        labels,
                        assignees,
                        milestone,
                        review_requests,
                        Some(author.map_or_else(|| "ghost".to_owned(), |a| a.login)),
                        None,
                    ),
                    Subject::Other => return None,
                };
            let mut requested = Requested::default();
            if let Some(r) = requests {
                let mut shown = 0u64;
                for asked in
                    crate::api::queries::nodes(r.nodes).filter_map(|r| r.requested_reviewer)
                {
                    shown += 1;
                    match asked {
                        Reviewer::User(u) => requested.users.push(u),
                        Reviewer::Bot(b) => requested.bots.push(b),
                        Reviewer::Team(t) => requested.teams.push(t),
                        Reviewer::Other => shown -= 1,
                    }
                }
                requested.left_out = r.total_count.saturating_sub(shown);
            }
            let pr = author.is_some();
            let org = match self.owner {
                Owner::Organization { login } if pr => Some(login),
                _ => None,
            };
            let issue_types = if pr {
                Capped::default()
            } else if let Some(list) = self.issue_types {
                let all = list.into_capped(|n| n);
                let off = all.items.iter().filter(|t| !t.is_enabled).count() as u64;
                let total = all.total().saturating_sub(off);
                let on = all
                    .items
                    .into_iter()
                    .filter(|t| t.is_enabled)
                    .map(|t| Named {
                        id: t.id,
                        name: t.name,
                    })
                    .collect();
                Capped::new(on, total)
            } else {
                Capped::default()
            };
            let sidebar = Sidebar {
                labels: named_list(labels),
                assignees: assignees.into_capped(|n| n),
                milestone,
                requested,
                author,
                all_labels: named_list(self.labels),
                users: self.assignable_users.into_capped(|n| n),
                milestones: named_list(self.milestones),
                teams: None,
                issue_types,
                issue_type,
            };
            Some((sidebar, org))
        }
    }
}
