//! What GitHub's GraphQL API answers [`crate::api::raw`]'s queries with, as
//! it's sent; [`crate::api::model`] holds what the rest of the app uses.

use crate::api::browse::Results;
use crate::api::model::{Capped, Label, MergeState, Mergeable, NodeId, ReviewDecision, Side};

/// GitHub's scalars that come as text: a time (ISO 8601), a URL, a commit
/// or other object's ID, and a number too big for GraphQL's `Int`.
pub type DateTime = String;
pub type Uri = String;
pub type GitObjectId = String;
pub type BigInt = String;

/// The non-null nodes of a GraphQL list.
pub(crate) fn nodes<T>(list: Option<Vec<Option<T>>>) -> impl Iterator<Item = T> {
    list.into_iter().flatten().flatten()
}

/// How many there are of something listed.
#[derive(serde::Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Total {
    pub total_count: u64,
}

/// A list's nodes.
#[derive(serde::Deserialize, Debug)]
pub struct Nodes<T> {
    pub nodes: Option<Vec<Option<T>>>,
}

/// The nodes that aren't null (one your token can't see is).
impl<T> IntoIterator for Nodes<T> {
    type Item = T;
    type IntoIter = std::iter::Flatten<std::vec::IntoIter<Option<T>>>;

    fn into_iter(self) -> Self::IntoIter {
        self.nodes.unwrap_or_default().into_iter().flatten()
    }
}

/// Some of a list's nodes, and how many there are in all.
#[derive(serde::Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Counted<T> {
    pub total_count: u64,
    pub nodes: Option<Vec<Option<T>>>,
}

impl<N> Counted<N> {
    /// Its nodes, each made an item by `item`, of its total.
    pub fn into_capped<T>(self, mut item: impl FnMut(N) -> T) -> Capped<T> {
        self.filter_capped(|node| Some(item(node)))
    }

    /// [`Self::into_capped`], the nodes `item` makes nothing of left out.
    pub fn filter_capped<T>(self, item: impl FnMut(N) -> Option<T>) -> Capped<T> {
        Capped::new(
            nodes(self.nodes).filter_map(item).collect(),
            self.total_count,
        )
    }
}

/// A page of a list's nodes, without a total count.
#[derive(serde::Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Page<T> {
    pub page_info: PageInfo,
    pub nodes: Option<Vec<Option<T>>>,
}

impl<N> Page<N> {
    /// The page as uncounted results, each node made an item by `item`.
    pub fn into_results<T>(self, item: impl FnMut(N) -> T) -> Results<T> {
        Results::uncounted(nodes(self.nodes).map(item).collect(), self.page_info.next())
    }
}

/// A page of a list's nodes, and how many there are in all (a search's
/// count of discussions included).
#[derive(serde::Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Paged<T> {
    #[serde(alias = "discussionCount")]
    pub total_count: u64,
    pub page_info: PageInfo,
    pub nodes: Option<Vec<Option<T>>>,
}

impl<N> Paged<N> {
    /// The page as results, each node made an item by `item`.
    pub fn into_results<T>(self, mut item: impl FnMut(N) -> T) -> Results<T> {
        self.filter_results(|node| Some(item(node)))
    }

    /// The page as results, the nodes `item` makes nothing of left out.
    pub fn filter_results<T>(self, item: impl FnMut(N) -> Option<T>) -> Results<T> {
        Results {
            total: self.total_count,
            items: nodes(self.nodes).filter_map(item).collect(),
            next: self.page_info.next(),
        }
    }
}

/// Who did something, or who something is: a user, a bot, an organization.
#[derive(serde::Deserialize, Debug)]
pub struct Actor {
    pub login: String,
}

/// What has only its name asked for: a branch, an app, a workflow, a topic.
#[derive(serde::Deserialize, Debug)]
pub struct Named {
    pub name: String,
}

/// An issue or pull request, by its number alone.
#[derive(serde::Deserialize, Debug)]
pub struct Numbered {
    pub number: u64,
}

/// Wire types of a single field, each its own type.
macro_rules! fragments {
    ($field:ident: $ty:ty; $($name:ident),* $(,)?) => {$(
        #[derive(serde::Deserialize, Debug)]
        #[serde(rename_all = "camelCase")]
        pub struct $name {
            pub $field: $ty,
        }
    )*};
}
pub(crate) use fragments;

// Node IDs.
fragments! {
    id: NodeId;
    Id,
}

#[derive(serde::Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct PrSummary {
    pub title: String,
    #[serde(flatten)]
    pub status: crate::api::model::PrStatus,
    pub updated_at: DateTime,
    pub author: Option<Actor>,
    pub additions: u64,
    pub deletions: u64,
    pub review_decision: Option<ReviewDecision>,
    pub commits: Nodes<CommitRollupNode>,
}

fragments! { name_with_owner: String; RepositoryName }

#[derive(serde::Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct CommitRollupNode {
    pub commit: CommitRollup,
}

fragments! { status_check_rollup: Option<StatusCheckRollup>; CommitRollup }

#[derive(serde::Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct StatusCheckRollup {
    pub state: StatusState,
}

#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, Copy)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum PullRequestState {
    Open,
    Closed,
    Merged,
}

#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, Copy)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum StatusState {
    Error,
    Expected,
    Failure,
    Pending,
    Success,
}

// ---- one pull request ------------------------------------------------------

#[derive(serde::Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct RepositoryWithPr {
    pub pull_request: Option<PrDetail>,
    pub merge_commit_allowed: bool,
    pub squash_merge_allowed: bool,
    pub rebase_merge_allowed: bool,
    pub viewer_default_merge_method: crate::api::change::MergeMethod,
    pub viewer_permission: Option<RepositoryPermission>,
    pub auto_merge_allowed: bool,
}

/// What you may do in a repository.
#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum RepositoryPermission {
    Admin,
    Maintain,
    Write,
    TriagePlus,
    Triage,
    Read,
}

impl RepositoryPermission {
    /// It may push, merge, and re-run or cancel workflows.
    pub fn writes(permission: Option<Self>) -> bool {
        matches!(permission, Some(Self::Admin | Self::Maintain | Self::Write))
    }
}

#[derive(serde::Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct PrDetail {
    pub id: NodeId,
    #[serde(flatten)]
    pub summary: PrSummary,
    pub body: String,
    pub created_at: DateTime,
    pub base_ref_name: String,
    pub head_ref_name: String,
    pub base_ref_oid: GitObjectId,
    pub head_ref_oid: GitObjectId,
    pub head_repository: Option<RepositoryName>,
    pub changed_files: u64,
    pub mergeable: Mergeable,
    pub merge_state_status: MergeState,
    pub viewer_can_close: bool,
    pub viewer_can_reopen: bool,
    pub viewer_can_update: bool,
    pub viewer_can_merge_as_admin: bool,
    pub viewer_did_author: bool,
    pub maintainer_can_modify: bool,
    pub is_cross_repository: bool,
    pub viewer_can_enable_auto_merge: bool,
    pub viewer_can_disable_auto_merge: bool,
    pub auto_merge_request: Option<AutoMergeRequest>,
    pub is_merge_queue_enabled: bool,
    pub merge_queue_entry: Option<MergeQueueEntry>,
    pub labels: Option<Counted<Label>>,
    pub milestone: Option<crate::api::model::MilestoneRef>,
    pub viewer_can_react: bool,
    pub viewer_can_label: bool,
    pub viewer_can_assign: bool,
    pub reaction_groups: Option<Vec<crate::api::edit::WireReactionGroup>>,
    pub assignees: Counted<Actor>,
    pub head_ref: Option<Id>,
    pub viewer_can_delete_head_ref: bool,
    pub locked: bool,
    pub active_lock_reason: Option<crate::api::timeline::LockReason>,
}

#[derive(serde::Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct AutoMergeRequest {
    pub enabled_by: Option<Actor>,
    pub merge_method: crate::api::change::MergeMethod,
}

#[derive(serde::Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct MergeQueueEntry {
    pub position: u64,
    pub state: crate::api::model::QueueState,
}

#[derive(serde::Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct PageInfo {
    pub has_next_page: bool,
    pub end_cursor: Option<String>,
}

impl PageInfo {
    /// The cursor for the next page, if there is one.
    pub fn next(self) -> Option<String> {
        self.end_cursor.filter(|_| self.has_next_page)
    }
}

// ---- review threads ----------------------------------------------------------

#[derive(serde::Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ReviewThread {
    pub id: NodeId,
    pub path: String,
    pub diff_side: Side,
    pub start_diff_side: Option<Side>,
    pub line: Option<u32>,
    pub start_line: Option<u32>,
    pub original_line: Option<u32>,
    pub original_start_line: Option<u32>,
    pub is_outdated: bool,
    pub is_resolved: bool,
    pub subject_type: ThreadSubjectType,
    pub viewer_can_reply: bool,
    pub viewer_can_resolve: bool,
    pub viewer_can_unresolve: bool,
    /// The first comment: it's on the line the thread is about.
    pub first_comment: Counted<FirstComment>,
    /// The newest replies, oldest first; with how many there are in all.
    pub comments: Counted<ReviewComment>,
}

#[derive(serde::Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ReviewComment {
    pub id: NodeId,
    pub author: Option<Actor>,
    pub body: String,
    pub created_at: DateTime,
    pub url: Uri,
    pub original_commit: Option<CommitOid>,
    pub state: ReviewCommentState,
    pub viewer_can_update: bool,
    pub viewer_can_delete: bool,
    pub viewer_can_react: bool,
    pub reaction_groups: Option<Vec<crate::api::edit::WireReactionGroup>>,
    /// The review that made it.
    pub pull_request_review: Option<ReviewDatabaseId>,
}

/// A thread's first comment, with the diff it was made on: the lines
/// it's about come last.
#[derive(serde::Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct FirstComment {
    #[serde(flatten)]
    pub comment: ReviewComment,
    pub diff_hunk: String,
}

// `databaseId` overflows GraphQL's `Int` on newer reviews.
fragments! { full_database_id: Option<BigInt>; ReviewDatabaseId }

#[derive(serde::Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct CommitOid {
    pub oid: GitObjectId,
}

#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ReviewCommentState {
    Pending,
    Submitted,
}

#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ThreadSubjectType {
    File,
    Line,
}
