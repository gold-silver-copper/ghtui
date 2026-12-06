//! What you're subscribed to: an issue's, a pull request's or a
//! discussion's thread, and a repository's watch settings. GitHub calls
//! all of them subscribables, with one mutation for them all.

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::api::client::{ApiError, GitHub};
use crate::api::model::{NodeId, RepoId};
use crate::api::raw;

/// What a subscription is to.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum Watched {
    /// A repository's notifications: its watch settings.
    Repo(RepoId),
    /// An issue's or a pull request's thread, by its number.
    Thread(RepoId, u64),
    Discussion(RepoId, u64),
}

impl Watched {
    pub fn repo(&self) -> &RepoId {
        match self {
            Watched::Repo(repo) | Watched::Thread(repo, _) | Watched::Discussion(repo, _) => repo,
        }
    }
}

impl std::fmt::Display for Watched {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Watched::Repo(repo) => write!(f, "{repo}"),
            Watched::Thread(repo, n) | Watched::Discussion(repo, n) => write!(f, "{repo}#{n}"),
        }
    }
}

/// Whether you're notified, as GitHub says it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum SubscriptionState {
    /// Never notified.
    Ignored,
    /// Notified of everything.
    Subscribed,
    /// Notified when you take part or are mentioned (for a repository,
    /// "Participating and @mentions").
    Unsubscribed,
}

/// Your subscription to something.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subscription {
    /// What the mutation changes.
    pub id: NodeId,
    /// `None` when GitHub doesn't say (it can't for some).
    pub state: Option<SubscriptionState>,
    /// GitHub lets you change it.
    pub can: bool,
}

impl GitHub {
    /// Your subscription to `of`.
    pub async fn subscription(&self, of: &Watched) -> Result<Subscription, ApiError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Wire {
            id: NodeId,
            viewer_subscription: Option<SubscriptionState>,
            viewer_can_subscribe: bool,
        }
        let subject = of.to_string();
        let repo = of.repo();
        let (query, vars, pointer) = match of {
            Watched::Repo(_) => (raw::WATCH_REPO, json!(repo), "/repository"),
            Watched::Thread(_, n) => (
                raw::WATCH_THREAD,
                json!({ "owner": repo.owner, "name": repo.name, "number": n }),
                "/repository/issueOrPullRequest",
            ),
            Watched::Discussion(_, n) => (
                raw::WATCH_DISCUSSION,
                json!({ "owner": repo.owner, "name": repo.name, "number": n }),
                "/repository/discussion",
            ),
        };
        let w: Wire = self.graphql_json(query, vars, subject, pointer).await?;
        Ok(Subscription {
            id: w.id,
            state: w.viewer_subscription,
            can: w.viewer_can_subscribe,
        })
    }

    /// Sets your subscription to `of` (the subscribable `id`). A
    /// repository's goes through REST, which the repo scope allows; a
    /// thread's only through GraphQL, which takes the notifications scope.
    pub async fn subscribe(
        &self,
        of: &Watched,
        id: &NodeId,
        state: SubscriptionState,
    ) -> Result<(), ApiError> {
        if let Watched::Repo(repo) = of {
            let path = format!("/repos/{repo}/subscription");
            let (subscribed, ignored) = match state {
                // Participating and @mentions is not watching at all.
                SubscriptionState::Unsubscribed => {
                    return self.rest_write(http::Method::DELETE, &path, None).await;
                }
                SubscriptionState::Subscribed => (true, false),
                SubscriptionState::Ignored => (false, true),
            };
            let body = json!({ "subscribed": subscribed, "ignored": ignored });
            return self.rest_write(http::Method::PUT, &path, Some(&body)).await;
        }
        self.mutate_json(
            raw::UPDATE_SUBSCRIPTION,
            json!({ "id": id, "state": state }),
        )
        .await
    }
}
