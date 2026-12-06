//! Every GraphQL query, as text: the long ones in `graphql/`, the ones
//! built at run time as functions. They're all here so a test can check
//! each against GitHub's schema, and that none cuts a list short without
//! saying so.

/// Queries given as text, one row each, and `RAW`: every one by name, so
/// the schema checks can't miss one.
macro_rules! raw {
    ($($(#[$doc:meta])* $name:ident = $query:expr;)*) => {
        $($(#[$doc])* pub(crate) const $name: &str = $query;)*

        #[cfg(test)]
        pub(crate) const RAW: &[(&str, &str)] = &[$((stringify!($name), $name)),*];
    };
}

/// A team's fields, as [`crate::api::browse::wire_teams::Team`] reads them.
const TEAM: &str =
    "slug name description privacy members { totalCount } repositories { totalCount }";

/// A milestone's fields, as [`crate::api::browse::wire_milestones::Milestone`] reads them.
const MILESTONE: &str = "number title description dueOn closed closedAt updatedAt openIssues: issues(states: OPEN) { totalCount } doneIssues: issues(states: CLOSED) { totalCount } openPrs: pullRequests(states: OPEN) { totalCount } donePrs: pullRequests(states: [CLOSED, MERGED]) { totalCount }";

/// What a discussion's comments and replies show, and what you may do
/// to them.
const DISCUSSION_REPLY: &str = "id databaseId author { login } body createdAt viewerCanUpdate viewerCanDelete viewerCanReact reactionGroups { content viewerHasReacted reactors { totalCount } } isMinimized minimizedReason viewerCanMinimize viewerCanUnminimize";

/// A discussion, its answer and its comments, with what you may do.
pub(crate) fn discussion() -> String {
    let comment = format!(
        "{DISCUSSION_REPLY} isAnswer upvoteCount viewerCanMarkAsAnswer viewerCanUnmarkAsAnswer"
    );
    format!(
        "query($owner: String!, $name: String!, $number: Int!) {{ repository(owner: $owner, name: $name) {{ discussion(number: $number) {{ id number title body author {{ login }} createdAt category {{ name isAnswerable }} isAnswered locked activeLockReason closed stateReason viewerCanClose viewerCanReopen viewerCanLabel upvoteCount viewerCanUpdate viewerCanReact reactionGroups {{ content viewerHasReacted reactors {{ totalCount }} }} answerChosenBy {{ login }} answer {{ {comment} }} comments(first: 50) {{ totalCount nodes {{ {comment} replies(first: 30) {{ totalCount nodes {{ {DISCUSSION_REPLY} }} }} }} }} }} }} }}"
    )
}

/// The latest commit touching each of `paths`: one `history` each.
pub(crate) fn last_commits(paths: &[String]) -> String {
    let quote = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
    let fields: String = paths
        .iter()
        .enumerate()
        .map(|(i, path)| {
            format!(
                "e{i}: history(first: 1, path: \"{}\") {{ nodes {{ oid messageHeadline committedDate author {{ name user {{ login }} }} }} }}\n",
                quote(path)
            )
        })
        .collect();
    format!(
        "query($owner: String!, $name: String!, $rev: String!) {{ repository(owner: $owner, name: $name) {{ object(expression: $rev) {{ ... on Commit {{ {fields} }} }} }} }}"
    )
}

/// Which of `names` are a branch or tag: one `ref` each (`$r0`, `$r1`…),
/// null for a name that isn't one.
pub(crate) fn refs_named(names: usize) -> String {
    let params: String = (0..names).map(|i| format!(", $r{i}: String!")).collect();
    let fields: String = (0..names)
        .map(|i| format!("r{i}: ref(qualifiedName: $r{i}) {{ name }} "))
        .collect();
    format!(
        "query($owner: String!, $name: String!{params}) {{ repository(owner: $owner, name: $name) {{ {fields}}} }}"
    )
}

/// People in `field` of `root` (`repository(owner: $owner, name: $name)`
/// or `user(login: $login)`), 30 at a time.
pub(crate) fn users(root: &str, field: &str) -> String {
    let params = if root.starts_with("repository") {
        "$owner: String!, $name: String!"
    } else {
        "$login: String!"
    };
    format!(
        "query({params}, $after: String) {{ node: {root} {{ list: {field}(first: 30, after: $after) {{ totalCount pageInfo {{ hasNextPage endCursor }} nodes {{ login name bio }} }} }} }}"
    )
}

/// Open or closed milestones, 25 at a time, soonest due first (closed:
/// latest due first), with how many there are of each.
pub(crate) fn milestones(closed: bool) -> String {
    let state = if closed { "CLOSED" } else { "OPEN" };
    format!(
        "query($owner: String!, $name: String!, $after: String) {{ repository(owner: $owner, name: $name) {{ open: milestones(states: OPEN) {{ totalCount }} closed: milestones(states: CLOSED) {{ totalCount }} milestones(first: 25, after: $after, states: {state}, orderBy: {{field: DUE_DATE, direction: {}}}) {{ totalCount pageInfo {{ hasNextPage endCursor }} nodes {{ {MILESTONE} }} }} }} }}",
        if closed { "DESC" } else { "ASC" }
    )
}

/// A milestone.
pub(crate) fn milestone() -> String {
    format!(
        "query($owner: String!, $name: String!, $number: Int!) {{ repository(owner: $owner, name: $name) {{ milestone(number: $number) {{ {MILESTONE} }} }} }}"
    )
}

/// An organization's teams by name, 30 at a time.
pub(crate) fn teams() -> String {
    format!(
        "query($org: String!, $after: String) {{ organization(login: $org) {{ teams(first: 30, after: $after, orderBy: {{field: NAME, direction: ASC}}) {{ totalCount pageInfo {{ hasNextPage endCursor }} nodes {{ {TEAM} }} }} }} }}"
    )
}

/// A team: its members, repositories and child teams.
pub(crate) fn team() -> String {
    format!(
        "query($org: String!, $slug: String!) {{ organization(login: $org) {{ team(slug: $slug) {{ {TEAM} viewerCanAdminister parentTeam {{ {TEAM} }} memberList: members(first: 50) {{ totalCount edges {{ role node {{ login name }} }} }} repoList: repositories(first: 50) {{ totalCount edges {{ permission node {{ nameWithOwner description stargazerCount }} }} }} childTeams(first: 50) {{ totalCount nodes {{ {TEAM} }} }} }} }} }}"
    )
}

raw! {
    PULL_REQUEST = include_str!("graphql/pull_request.graphql");
    THREADS = include_str!("graphql/threads.graphql");
    REPO = include_str!("graphql/repo.graphql");
    BROWSE_SEARCH = include_str!("graphql/browse_search.graphql");
    ISSUE = include_str!("graphql/issue.graphql");
    PR_ACTIVITY = include_str!("graphql/pr_activity.graphql");
    /// A commit by revision (`<sha>`, short or full).
    COMMIT = include_str!("graphql/commit.graphql");
    /// A revision's commits, newest first (touching `path`, if given).
    HISTORY = include_str!("graphql/history.graphql");
    /// The checks on a pull request's head.
    PR_CHECKS = include_str!("graphql/pr_checks.graphql");
    /// A later page of a commit's checks (by its oid in `expression`): a
    /// re-run on a later page is a check's newest run.
    CONTEXTS = include_str!("graphql/contexts.graphql");
    /// The checks on a commit, by revision.
    COMMIT_CHECKS = include_str!("graphql/commit_checks.graphql");
    PROFILE = include_str!("graphql/profile.graphql");
    /// A page of a pull request's reviews, oldest first.
    REVIEWS = include_str!("graphql/reviews.graphql");

    /// A search for discussions, 30 at a time.
    DISCUSSION_SEARCH = "query($q: String!, $after: String) { search(type: DISCUSSION, query: $q, first: 30, after: $after) { discussionCount pageInfo { hasNextPage endCursor } nodes { ... on Discussion { repository { nameWithOwner } number title author { login } category { name } comments { totalCount } isAnswered upvoteCount updatedAt } } } }";

    /// Branches by name, 30 at a time, each with its pull requests.
    BRANCHES = "query($owner: String!, $name: String!, $after: String) { repository(owner: $owner, name: $name) { defaultBranchRef { name } refs(refPrefix: \"refs/heads/\", first: 30, after: $after, orderBy: {field: ALPHABETICAL, direction: ASC}) { totalCount pageInfo { hasNextPage endCursor } nodes { name target { ... on Commit { oid messageHeadline committedDate author { name user { login } } } } associatedPullRequests(first: 10, orderBy: {field: CREATED_AT, direction: DESC}) { nodes { number state isDraft headRefName repository { nameWithOwner } } } } } } }";

    /// Deployments, newest first, and the environments.
    DEPLOYMENTS = "query($owner: String!, $name: String!, $after: String, $envs: [String!]) { repository(owner: $owner, name: $name) { environments(first: 50) { totalCount nodes { name } } deployments(first: 25, after: $after, environments: $envs, orderBy: {field: CREATED_AT, direction: DESC}) { totalCount pageInfo { hasNextPage endCursor } nodes { environment state createdAt creator { login } ref { name } commitOid latestStatus { logUrl environmentUrl } } } } }";

    /// A file's blame.
    BLAME = "query($owner: String!, $name: String!, $rev: String!, $path: String!) { repository(owner: $owner, name: $name) { object(expression: $rev) { ... on Commit { blame(path: $path) { ranges { startingLine endingLine age commit { oid messageHeadline committedDate author { name user { login } } } } } } } } }";

    /// Someone's public gists, most recently updated first.
    GISTS = "query($login: String!, $after: String) { user(login: $login) { gists(first: 30, after: $after, privacy: PUBLIC, orderBy: {field: UPDATED_AT, direction: DESC}) { totalCount pageInfo { hasNextPage endCursor } nodes { name description updatedAt stargazerCount files(limit: 5) { name } comments { totalCount } } } } }";

    /// Discussions' URLs and repositories, to find where an organization's are.
    DISCUSSION_URLS = "query($q: String!, $after: String) { search(type: DISCUSSION, query: $q, first: 100, after: $after) { discussionCount pageInfo { hasNextPage endCursor } nodes { ... on Discussion { url repository { nameWithOwner } } } } }";

    /// A repository's discussion categories.
    DISCUSSION_CATEGORIES = "query($owner: String!, $name: String!) { repository(owner: $owner, name: $name) { discussionCategories(first: 50) { totalCount nodes { id name slug } } } }";

    /// A repository's discussions, most recently updated first.
    DISCUSSIONS = "query($owner: String!, $name: String!, $after: String, $category: ID) { repository(owner: $owner, name: $name) { discussions(first: 25, after: $after, categoryId: $category, orderBy: {field: UPDATED_AT, direction: DESC}) { totalCount pageInfo { hasNextPage endCursor } nodes { number title author { login } category { name } comments { totalCount } isAnswered upvoteCount updatedAt } } } }";

    /// A comment on a discussion, or a reply in a comment's thread.
    ADD_DISCUSSION_COMMENT = "mutation($discussion: ID!, $replyTo: ID, $body: String!) { addDiscussionComment(input: {discussionId: $discussion, replyToId: $replyTo, body: $body}) { comment { id } } }";

    /// New text for a discussion comment or reply.
    UPDATE_DISCUSSION_COMMENT = "mutation($id: ID!, $body: String!) { updateDiscussionComment(input: {commentId: $id, body: $body}) { comment { id } } }";

    /// New text for a discussion's post.
    UPDATE_DISCUSSION = "mutation($id: ID!, $body: String!) { updateDiscussion(input: {discussionId: $id, body: $body}) { discussion { id } } }";

    DELETE_DISCUSSION_COMMENT = "mutation($id: ID!) { deleteDiscussionComment(input: {id: $id}) { comment { id } } }";

    MARK_ANSWER = "mutation($id: ID!) { markDiscussionCommentAsAnswer(input: {id: $id}) { discussion { id } } }";

    UNMARK_ANSWER = "mutation($id: ID!) { unmarkDiscussionCommentAsAnswer(input: {id: $id}) { discussion { id } } }";

    /// What a new issue or pull request can have: labels, people to assign,
    /// open milestones, the issue templates' files, the pull request template,
    /// and what you may do.
    NEW_FORM = "query($owner: String!, $name: String!) { repository(owner: $owner, name: $name) { id viewerCanCreateIssues hasIssuesEnabled isArchived viewerPermission defaultBranchRef { name } labels(first: 100, orderBy: {field: NAME, direction: ASC}) { totalCount nodes { id name color description } } assignableUsers(first: 100) { totalCount nodes { id login name } } milestones(first: 100, states: OPEN, orderBy: {field: DUE_DATE, direction: ASC}) { totalCount nodes { id title dueOn } } issueTemplates: object(expression: \"HEAD:.github/ISSUE_TEMPLATE\") { ... on Tree { entries { name object { ... on Blob { text } } } } } pullRequestTemplates { filename body } } }";

    /// Branches by name, 100 at a time; with the first page, the newest 100 tags.
    REFS = "query($owner: String!, $name: String!, $after: String, $tags: Boolean!) { repository(owner: $owner, name: $name) { heads: refs(refPrefix: \"refs/heads/\", first: 100, after: $after, orderBy: {field: ALPHABETICAL, direction: ASC}) { totalCount pageInfo { hasNextPage endCursor } nodes { name } } tags: refs(refPrefix: \"refs/tags/\", first: 100, orderBy: {field: TAG_COMMIT_DATE, direction: DESC}) @include(if: $tags) { totalCount pageInfo { hasNextPage endCursor } nodes { name } } } }";

    /// Dependabot's pull request for a vulnerability alert, or why it
    /// couldn't make one.
    DEPENDABOT_UPDATE = "query($owner: String!, $name: String!, $number: Int!) { repository(owner: $owner, name: $name) { vulnerabilityAlert(number: $number) { dependabotUpdate { pullRequest { number title state } error { title body } } } } }";

    /// An issue's or pull request's node ID.
    ISSUE_OR_PR_ID = "query($owner: String!, $name: String!, $number: Int!) { repository(owner: $owner, name: $name) { issueOrPullRequest(number: $number) { ... on Issue { id } ... on PullRequest { id } } } }";

    // ---- managing an issue, a pull request or a discussion ([`crate::api::manage`]) ----

    CONVERT_TO_DRAFT = "mutation($id: ID!) { convertPullRequestToDraft(input: {pullRequestId: $id}) { pullRequest { id } } }";

    CHANGE_BASE = "mutation($id: ID!, $base: String!) { updatePullRequest(input: {pullRequestId: $id, baseRefName: $base}) { pullRequest { id } } }";

    LOCK = "mutation($id: ID!, $reason: LockReason) { lockLockable(input: {lockableId: $id, lockReason: $reason}) { lockedRecord { locked } } }";

    UNLOCK = "mutation($id: ID!) { unlockLockable(input: {lockableId: $id}) { unlockedRecord { locked } } }";

    PIN_ISSUE = "mutation($id: ID!) { pinIssue(input: {issueId: $id}) { issue { id } } }";

    UNPIN_ISSUE = "mutation($id: ID!) { unpinIssue(input: {issueId: $id}) { issue { id } } }";

    HIDE_COMMENT = "mutation($id: ID!, $reason: ReportedContentClassifiers!) { minimizeComment(input: {subjectId: $id, classifier: $reason}) { minimizedComment { isMinimized } } }";

    UNHIDE_COMMENT = "mutation($id: ID!) { unminimizeComment(input: {subjectId: $id}) { unminimizedComment { isMinimized } } }";

    CLOSE_AS_DUPLICATE = "mutation($id: ID!, $of: ID!) { closeIssue(input: {issueId: $id, stateReason: DUPLICATE, duplicateIssueId: $of}) { issue { id } } }";

    ADD_SUB_ISSUE = "mutation($id: ID!, $child: ID!) { addSubIssue(input: {issueId: $id, subIssueId: $child}) { issue { id } } }";

    REMOVE_SUB_ISSUE = "mutation($id: ID!, $child: ID!) { removeSubIssue(input: {issueId: $id, subIssueId: $child}) { issue { id } } }";

    MOVE_SUB_ISSUE = "mutation($id: ID!, $child: ID!, $before: ID, $after: ID) { reprioritizeSubIssue(input: {issueId: $id, subIssueId: $child, beforeId: $before, afterId: $after}) { issue { id } } }";

    ADD_BLOCKED_BY = "mutation($id: ID!, $by: ID!) { addBlockedBy(input: {issueId: $id, blockingIssueId: $by}) { issue { id } } }";

    REMOVE_BLOCKED_BY = "mutation($id: ID!, $by: ID!) { removeBlockedBy(input: {issueId: $id, blockingIssueId: $by}) { issue { id } } }";

    /// The commit a repository's default branch is at.
    DEFAULT_BRANCH_OID = "query($owner: String!, $name: String!) { repository(owner: $owner, name: $name) { defaultBranchRef { target { oid } } } }";

    LINK_BRANCH = "mutation($id: ID!, $oid: GitObjectID!, $name: String!) { createLinkedBranch(input: {issueId: $id, oid: $oid, name: $name}) { linkedBranch { id } } }";

    CLOSE_DISCUSSION = "mutation($id: ID!, $reason: DiscussionCloseReason) { closeDiscussion(input: {discussionId: $id, reason: $reason}) { discussion { id } } }";

    REOPEN_DISCUSSION = "mutation($id: ID!) { reopenDiscussion(input: {discussionId: $id}) { discussion { id } } }";

    REVERT_PR = "mutation($id: ID!) { revertPullRequest(input: {pullRequestId: $id}) { revertPullRequest { number } } }";

    TRANSFER_ISSUE = "mutation($id: ID!, $repo: ID!) { transferIssue(input: {issueId: $id, repositoryId: $repo}) { issue { number repository { nameWithOwner } } } }";

    START_DISCUSSION = "mutation($repo: ID!, $category: ID!, $title: String!, $body: String!) { createDiscussion(input: {repositoryId: $repo, categoryId: $category, title: $title, body: $body}) { discussion { number } } }";

    /// An owner's own repositories, most recently pushed first, with what you
    /// may do in each: where an issue can move.
    TRANSFER_TARGETS = "query($login: String!) { repositoryOwner(login: $login) { repositories(first: 100, ownerAffiliations: [OWNER], orderBy: {field: PUSHED_AT, direction: DESC}) { totalCount nodes { id nameWithOwner hasIssuesEnabled isArchived viewerPermission } } } }";

    /// A repository's open issues, most recently updated first.
    OPEN_ISSUES = "query($owner: String!, $name: String!) { repository(owner: $owner, name: $name) { issues(first: 50, states: OPEN, orderBy: {field: UPDATED_AT, direction: DESC}) { totalCount nodes { number title } } } }";

    /// A repository's discussion categories, and their forms' files.
    DISCUSSION_FORMS = "query($owner: String!, $name: String!) { repository(owner: $owner, name: $name) { id discussionCategories(first: 50) { totalCount nodes { id name slug description isAnswerable } } templates: object(expression: \"HEAD:.github/DISCUSSION_TEMPLATE\") { ... on Tree { entries { name object { ... on Blob { text } } } } } } }";

    /// A branch's merge queue: the first 50 entries, in order.
    MERGE_QUEUE = "query($owner: String!, $name: String!, $branch: String) { repository(owner: $owner, name: $name) { mergeQueue(branch: $branch) { configuration { mergeMethod } entries(first: 50) { totalCount nodes { position state enqueuedAt estimatedTimeToMerge solo jump enqueuer { login } pullRequest { number title author { login } } } } } } }";

    // ---- following people, and your status ([`crate::api::social`]) ----

    FOLLOW_USER = "mutation($id: ID!) { followUser(input: {userId: $id}) { user { id } } }";

    UNFOLLOW_USER = "mutation($id: ID!) { unfollowUser(input: {userId: $id}) { user { id } } }";

    FOLLOW_ORG = "mutation($id: ID!) { followOrganization(input: {organizationId: $id}) { organization { id } } }";

    UNFOLLOW_ORG = "mutation($id: ID!) { unfollowOrganization(input: {organizationId: $id}) { organization { id } } }";

    /// Sets your status; with no emoji and no message, clears it.
    CHANGE_STATUS = "mutation($emoji: String, $message: String, $busy: Boolean, $expires: DateTime) { changeUserStatus(input: {emoji: $emoji, message: $message, limitedAvailability: $busy, expiresAt: $expires}) { status { id } } }";

    // ---- code owners ([`crate::api::codeowners`]) ----

    /// The CODEOWNERS file in each place GitHub looks (`REV:path`), and
    /// the problems GitHub found in the one it reads.
    CODEOWNERS = "query($owner: String!, $name: String!, $github: String!, $root: String!, $docs: String!, $ref: String) { repository(owner: $owner, name: $name) { github: object(expression: $github) { ... on Blob { text } } root: object(expression: $root) { ... on Blob { text } } docs: object(expression: $docs) { ... on Blob { text } } codeowners(refName: $ref) { errors { line column kind message suggestion } } } }";

    /// Only the problems, where git read the file.
    CODEOWNERS_ERRORS = "query($owner: String!, $name: String!, $ref: String) { repository(owner: $owner, name: $name) { codeowners(refName: $ref) { errors { line column kind message suggestion } } } }";

    // ---- changes ([`crate::api::change`]) ----

    ADD_COMMENT = "mutation($subject: ID!, $body: String!) { addComment(input: {subjectId: $subject, body: $body}) { clientMutationId } }";
    REPLY_THREAD = "mutation($threadId: ID!, $body: String!) { addPullRequestReviewThreadReply(input: {pullRequestReviewThreadId: $threadId, body: $body}) { clientMutationId } }";
    ADD_STAR = "mutation($id: ID!) { addStar(input: {starrableId: $id}) { clientMutationId } }";
    REMOVE_STAR = "mutation($id: ID!) { removeStar(input: {starrableId: $id}) { clientMutationId } }";
    MERGE_PR = "mutation($pr: ID!, $method: PullRequestMergeMethod, $head: GitObjectID) { mergePullRequest(input: {pullRequestId: $pr, mergeMethod: $method, expectedHeadOid: $head}) { clientMutationId } }";
    ENABLE_AUTO_MERGE = "mutation($pr: ID!, $method: PullRequestMergeMethod, $head: GitObjectID) { enablePullRequestAutoMerge(input: {pullRequestId: $pr, mergeMethod: $method, expectedHeadOid: $head}) { clientMutationId } }";
    DISABLE_AUTO_MERGE = "mutation($id: ID!) { disablePullRequestAutoMerge(input: {pullRequestId: $id}) { clientMutationId } }";
    ENQUEUE_PR = "mutation($pr: ID!, $head: GitObjectID) { enqueuePullRequest(input: {pullRequestId: $pr, expectedHeadOid: $head}) { clientMutationId } }";
    DEQUEUE_PR = "mutation($id: ID!) { dequeuePullRequest(input: {id: $id}) { clientMutationId } }";
    CLOSE_PR = "mutation($id: ID!) { closePullRequest(input: {pullRequestId: $id}) { clientMutationId } }";
    REOPEN_PR = "mutation($id: ID!) { reopenPullRequest(input: {pullRequestId: $id}) { clientMutationId } }";
    CLOSE_ISSUE = "mutation($issue: ID!, $reason: IssueClosedStateReason) { closeIssue(input: {issueId: $issue, stateReason: $reason}) { clientMutationId } }";
    REOPEN_ISSUE = "mutation($id: ID!) { reopenIssue(input: {issueId: $id}) { clientMutationId } }";
    MARK_READY = "mutation($id: ID!) { markPullRequestReadyForReview(input: {pullRequestId: $id}) { clientMutationId } }";
    UPDATE_BRANCH = "mutation($pr: ID!, $method: PullRequestBranchUpdateMethod, $head: GitObjectID) { updatePullRequestBranch(input: {pullRequestId: $pr, updateMethod: $method, expectedHeadOid: $head}) { clientMutationId } }";

    // ---- subscriptions ([`crate::api::watch`]) ----

    WATCH_REPO = "query($owner: String!, $name: String!) { repository(owner: $owner, name: $name) { id viewerSubscription viewerCanSubscribe } }";
    WATCH_THREAD = "query($owner: String!, $name: String!, $number: Int!) { repository(owner: $owner, name: $name) { issueOrPullRequest(number: $number) { ... on Issue { id viewerSubscription viewerCanSubscribe } ... on PullRequest { id viewerSubscription viewerCanSubscribe } } } }";
    WATCH_DISCUSSION = "query($owner: String!, $name: String!, $number: Int!) { repository(owner: $owner, name: $name) { discussion(number: $number) { id viewerSubscription viewerCanSubscribe } } }";
    UPDATE_SUBSCRIPTION = "mutation($id: ID!, $state: SubscriptionState!) { updateSubscription(input: {subscribableId: $id, state: $state}) { clientMutationId } }";

    // ---- releases ([`crate::api::release`]) ----

    TAG_LOOK = "query($owner: String!, $name: String!, $qualified: String!, $tag: String!) { repository(owner: $owner, name: $name) { tag: ref(qualifiedName: $qualified) { name } release(tagName: $tag) { isDraft url } } }";

    // ---- creating issues & PRs ([`crate::api::create`]) ----

    CREATE_ISSUE = "mutation($repo: ID!, $title: String!, $body: String, $labels: [ID!], $assignees: [ID!], $milestone: ID) { createIssue(input: {repositoryId: $repo, title: $title, body: $body, labelIds: $labels, assigneeIds: $assignees, milestoneId: $milestone}) { issue { number } } }";
    CREATE_PR = "mutation($repo: ID!, $base: String!, $head: String!, $title: String!, $body: String, $draft: Boolean) { createPullRequest(input: {repositoryId: $repo, baseRefName: $base, headRefName: $head, title: $title, body: $body, draft: $draft}) { pullRequest { number } } }";

    // ---- edits ([`crate::api::edit`]) ----

    UPDATE_ISSUE_BODY = "mutation($id: ID!, $body: String!) { updateIssue(input: {id: $id, body: $body}) { clientMutationId } }";
    UPDATE_PR_BODY = "mutation($id: ID!, $body: String!) { updatePullRequest(input: {pullRequestId: $id, body: $body}) { clientMutationId } }";
    UPDATE_ISSUE_COMMENT = "mutation($id: ID!, $body: String!) { updateIssueComment(input: {id: $id, body: $body}) { clientMutationId } }";
    UPDATE_REVIEW_COMMENT = "mutation($id: ID!, $body: String!) { updatePullRequestReviewComment(input: {pullRequestReviewCommentId: $id, body: $body}) { clientMutationId } }";
    DELETE_ISSUE_COMMENT = "mutation($id: ID!) { deleteIssueComment(input: {id: $id}) { clientMutationId } }";
    DELETE_REVIEW_COMMENT = "mutation($id: ID!) { deletePullRequestReviewComment(input: {id: $id}) { clientMutationId } }";
    UPDATE_REVIEW = "mutation($id: ID!, $body: String!) { updatePullRequestReview(input: {pullRequestReviewId: $id, body: $body}) { clientMutationId } }";
    DELETE_REVIEW = "mutation($id: ID!) { deletePullRequestReview(input: {pullRequestReviewId: $id}) { clientMutationId } }";
    UPDATE_ISSUE_TITLE = "mutation($id: ID!, $title: String!) { updateIssue(input: {id: $id, title: $title}) { clientMutationId } }";
    UPDATE_PR_TITLE = "mutation($id: ID!, $title: String!) { updatePullRequest(input: {pullRequestId: $id, title: $title}) { clientMutationId } }";
    ADD_REACTION = "mutation($subject: ID!, $content: ReactionContent!) { addReaction(input: {subjectId: $subject, content: $content}) { clientMutationId } }";
    REMOVE_REACTION = "mutation($subject: ID!, $content: ReactionContent!) { removeReaction(input: {subjectId: $subject, content: $content}) { clientMutationId } }";
    ADD_LABELS = "mutation($subject: ID!, $ids: [ID!]!) { addLabelsToLabelable(input: {labelableId: $subject, labelIds: $ids}) { clientMutationId } }";
    REMOVE_LABELS = "mutation($subject: ID!, $ids: [ID!]!) { removeLabelsFromLabelable(input: {labelableId: $subject, labelIds: $ids}) { clientMutationId } }";
    ADD_ASSIGNEES = "mutation($subject: ID!, $ids: [ID!]!) { addAssigneesToAssignable(input: {assignableId: $subject, assigneeIds: $ids}) { clientMutationId } }";
    REMOVE_ASSIGNEES = "mutation($subject: ID!, $ids: [ID!]!) { removeAssigneesFromAssignable(input: {assignableId: $subject, assigneeIds: $ids}) { clientMutationId } }";
    REQUEST_REVIEWS = "mutation($pr: ID!, $users: [ID!], $teams: [ID!], $bots: [ID!]) { requestReviews(input: {pullRequestId: $pr, userIds: $users, teamIds: $teams, botIds: $bots}) { clientMutationId } }";
    SET_ISSUE_MILESTONE = "mutation($id: ID!, $milestone: ID) { updateIssue(input: {id: $id, milestoneId: $milestone}) { clientMutationId } }";
    SET_PR_MILESTONE = "mutation($id: ID!, $milestone: ID) { updatePullRequest(input: {pullRequestId: $id, milestoneId: $milestone}) { clientMutationId } }";
    SET_ISSUE_TYPE = "mutation($issue: ID!, $issueType: ID) { updateIssueIssueType(input: {issueId: $issue, issueTypeId: $issueType}) { clientMutationId } }";
    SIDEBAR = "query($owner: String!, $name: String!, $number: Int!) { repository(owner: $owner, name: $name) { issueOrPullRequest(number: $number) { __typename ... on Issue { labels(first: 100) { totalCount nodes { id name } } assignees(first: 100) { totalCount nodes { id login } } milestone { id title } issueType { id name } } ... on PullRequest { labels(first: 100) { totalCount nodes { id name } } assignees(first: 100) { totalCount nodes { id login } } milestone { id title } author { login } reviewRequests(first: 100) { totalCount nodes { requestedReviewer { __typename ... on User { id login } ... on Bot { id login } ... on Team { id combinedSlug } } } } } } labels(first: 100) { totalCount nodes { id name } } assignableUsers(first: 100) { totalCount nodes { id login } } milestones(first: 100, states: [OPEN]) { totalCount nodes { id title } } issueTypes(first: 100) { totalCount nodes { id name isEnabled } } owner { __typename ... on Organization { login } } } }";
    ORG_TEAMS = "query($org: String!) { organization(login: $org) { teams(first: 100) { totalCount nodes { id combinedSlug } } } }";

    // ---- pull request review mutations ([`crate::api::client`]) ----

    MARK_FILE_VIEWED = "mutation($pullRequestId: ID!, $path: String!) { markFileAsViewed(input: {pullRequestId: $pullRequestId, path: $path}) { clientMutationId } }";
    UNMARK_FILE_VIEWED = "mutation($pullRequestId: ID!, $path: String!) { unmarkFileAsViewed(input: {pullRequestId: $pullRequestId, path: $path}) { clientMutationId } }";
    START_REVIEW = "mutation($pullRequestId: ID!, $commit: GitObjectID!) { addPullRequestReview(input: {pullRequestId: $pullRequestId, commitOID: $commit}) { pullRequestReview { id } } }";
    ADD_REVIEW_THREAD = "mutation($input: AddPullRequestReviewThreadInput!) { addPullRequestReviewThread(input: $input) { thread { id } } }";
    SUBMIT_REVIEW = "mutation($reviewId: ID!, $event: PullRequestReviewEvent!, $body: String) { submitPullRequestReview(input: {pullRequestReviewId: $reviewId, event: $event, body: $body}) { pullRequestReview { id } } }";
    RESOLVE_THREAD = "mutation($threadId: ID!) { resolveReviewThread(input: {threadId: $threadId}) { thread { id } } }";
    UNRESOLVE_THREAD = "mutation($threadId: ID!) { unresolveReviewThread(input: {threadId: $threadId}) { thread { id } } }";

    // ---- pull request queries ([`crate::api::client`]) ----

    BEHIND = "query($owner: String!, $name: String!, $base: String!, $head: String!) { repository(owner: $owner, name: $name) { ref(qualifiedName: $base) { compare(headRef: $head) { behindBy } } } }";
    PR_FILES = "query($owner: String!, $name: String!, $number: Int!, $after: String) { repository(owner: $owner, name: $name) { pullRequest(number: $number) { id files(first: 100, after: $after) { pageInfo { hasNextPage endCursor } nodes { path viewerViewedState } } } } }";
    PENDING_REVIEW = "query($owner: String!, $name: String!, $number: Int!) { repository(owner: $owner, name: $name) { pullRequest(number: $number) { id reviews(first: 1, states: [PENDING]) { nodes { id commit { oid } comments { totalCount } } } } } }";
    LAST_REVIEW = "query($owner: String!, $name: String!, $number: Int!, $login: String!) { repository(owner: $owner, name: $name) { pullRequest(number: $number) { reviews(author: $login, last: 20) { nodes { state commit { oid } } } } } }";
    ROLLUPS = "query($ids: [ID!]!) { nodes(ids: $ids) { __typename ... on PullRequest { id commits(last: 1) { nodes { commit { statusCheckRollup { state } } } } } } }";

    // ---- releases and tags ([`crate::api::browse`]) ----

    RELEASES = "query($owner: String!, $name: String!, $after: String) { repository(owner: $owner, name: $name) { releases(first: 20, after: $after, orderBy: {field: CREATED_AT, direction: DESC}) { totalCount pageInfo { hasNextPage endCursor } nodes { databaseId name tagName publishedAt isPrerelease isDraft isLatest author { login } } } } }";
    RELEASE = "query($owner: String!, $name: String!, $tag: String!) { repository(owner: $owner, name: $name) { release(tagName: $tag) { databaseId name tagName publishedAt isPrerelease isDraft isLatest author { login } description releaseAssets(first: 50) { totalCount nodes { name size downloadCount downloadUrl } } } } }";
    TAGS = "query($owner: String!, $name: String!, $after: String) { repository(owner: $owner, name: $name) { refs(refPrefix: \"refs/tags/\", first: 30, after: $after, orderBy: {field: TAG_COMMIT_DATE, direction: DESC}) { totalCount pageInfo { hasNextPage endCursor } nodes { name target { __typename ... on Commit { oid committedDate } ... on Tag { target { __typename ... on Commit { oid committedDate } } } } } } } }";

    // ---- repository lists, state counts, objects ([`crate::api::browse`]) ----

    FORKS = "query($owner: String!, $name: String!, $after: String) { repository(owner: $owner, name: $name) { forks(first: 30, after: $after, orderBy: {field: STARGAZERS, direction: DESC}) { totalCount pageInfo { hasNextPage endCursor } nodes { nameWithOwner description stargazerCount forkCount primaryLanguage { name color } pushedAt isPrivate isFork isArchived } } } }";
    OWNER_REPOS = "query($login: String!, $after: String, $order: RepositoryOrder) { repositoryOwner(login: $login) { repositories(first: 30, after: $after, orderBy: $order, ownerAffiliations: [OWNER]) { totalCount pageInfo { hasNextPage endCursor } nodes { nameWithOwner description stargazerCount forkCount primaryLanguage { name color } pushedAt isPrivate isFork isArchived } } } }";
    STARRED = "query($login: String!, $after: String) { user(login: $login) { starredRepositories(first: 30, after: $after, orderBy: {field: STARRED_AT, direction: DESC}) { totalCount pageInfo { hasNextPage endCursor } nodes { nameWithOwner description stargazerCount forkCount primaryLanguage { name color } pushedAt isPrivate isFork isArchived } } } }";
    WATCHING = "query($after: String) { viewer { watching(first: 30, after: $after) { totalCount pageInfo { hasNextPage endCursor } nodes { nameWithOwner description stargazerCount forkCount primaryLanguage { name color } pushedAt isPrivate isFork isArchived } } } }";
    STATE_COUNTS = "query($open: String!, $closed: String!) { open: search(query: $open, type: ISSUE, first: 0) { issueCount } closed: search(query: $closed, type: ISSUE, first: 0) { issueCount } }";
    OBJECT = "query($owner: String!, $name: String!, $expression: String!) { repository(owner: $owner, name: $name) { object(expression: $expression) { __typename ... on Tree { entries { name path type mode size } } ... on Blob { text isBinary byteSize isTruncated } } } }";
}

/// Every query here, by name; those built at run time with sample input.
#[cfg(test)]
pub(crate) fn all() -> Vec<(&'static str, String)> {
    let built = [
        ("discussion", discussion()),
        (
            "last_commits",
            last_commits(&["src/a \"b\".rs".into(), "README.md".into()]),
        ),
        ("refs_named", refs_named(3)),
        ("milestones(open)", milestones(false)),
        ("milestones(closed)", milestones(true)),
        ("milestone", milestone()),
        ("teams", teams()),
        ("team", team()),
        (
            "users(repository)",
            users("repository(owner: $owner, name: $name)", "stargazers"),
        ),
        (
            "users(repository)",
            users("repository(owner: $owner, name: $name)", "watchers"),
        ),
        ("users(user)", users("user(login: $login)", "followers")),
        ("users(user)", users("user(login: $login)", "following")),
    ];
    RAW.iter()
        .map(|&(name, query)| (name, query.to_owned()))
        .chain(built)
        .collect()
}
