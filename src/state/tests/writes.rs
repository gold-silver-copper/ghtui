//! Writes made from forms and pickers: making a release, your gists, a
//! wiki's pages and your subscriptions. Each asks where GitHub would,
//! sends one change, and the page follows GitHub until it shows it.

use crate::api::gist::{FileChange, MadeGist};
use crate::api::release::{Made, NewRelease, TagLook};
use crate::api::watch::{Subscription, SubscriptionState, Watched};
use crate::route::{gists, releases};
use ratatui_textarea::CursorMove;

use super::*;

/// Replaces the composer's text with `text`.
fn write(s: &mut State, text: &str) {
    let c = fixtures::composer(s);
    c.input.select_all();
    c.input.cut();
    c.input.insert_str(text);
}

/// `,V` opens a repository's new release on its tag; a new tag is looked
/// for on GitHub, then the composer takes the title and notes. Making it
/// asks whether to publish or save a draft; once made, its page opens
/// and follows GitHub until it shows it.
#[test]
fn a_release_is_made_from_a_new_tag_and_its_page_follows() {
    let mut s = with_repo();
    let cmds = act(&mut s, Action::NewRelease);
    let repo = ghtui();
    assert_eq!(
        s.route(),
        Some(&Route::Releases(releases::NewRelease(repo.clone())))
    );
    assert!(
        fixtures::asks(&cmds, &DataKey::Tags(repo.clone())),
        "{cmds:?}"
    );
    let tags = Data::from(fixtures::tags());
    fetched(&mut s, DataKey::Tags(repo.clone()), tags);
    assert!(
        matches!(&s.overlay, Some(Overlay::Picker(_))),
        "the tag first"
    );
    let cmds = press(&mut s, "v9.0<Enter>");
    let look = DataKey::TagLook(repo.clone(), "v9.0".into());
    assert!(fixtures::asks(&cmds, &look), "{cmds:?}");
    let new_tag = TagLook {
        exists: false,
        release: None,
    };
    fixtures::fetched(&mut s, look, Data::from(new_tag));
    assert!(
        page_text(&s).contains("v9.0 is a new tag"),
        "the form behind the composer says what GitHub found"
    );
    write(&mut s, "Nine\n\nWhat changed.");
    press(&mut s, "<Esc>");

    press(&mut s, "<C-s>");
    assert_eq!(overlay!(s, Ask).choices.len(), 2, "publish or save a draft");
    let sent = press(&mut s, "<Enter>");
    let new = NewRelease {
        repo: repo.clone(),
        tag: "v9.0".into(),
        target: None,
        name: "Nine".into(),
        notes: "What changed.".into(),
        draft: false,
        prerelease: false,
        latest: true,
    };
    let route = Route::Releases(releases::NewRelease(repo.clone()));
    let create = crate::release::Save {
        route,
        id: None,
        new,
    };
    assert_eq!(sent, [fixtures::start(create.clone())]);

    let made = Made {
        tag_name: "v9.0".into(),
        draft: false,
        html_url: String::new(),
    };
    fixtures::done(&mut s, create, Ok(made));
    let page = Route::Releases(releases::Release {
        repo: repo.clone(),
        tag: "v9.0".into(),
    });
    assert_eq!(s.route(), Some(&page));
    says(&s, "Published v9.0");
    let release = Data::from(fixtures::release(true));
    fetched(&mut s, DataKey::Release(repo, "v9.0".into()), release);
}

/// A tag that has a release already can't have another: the form says
/// so, and nothing is asked.
#[test]
fn a_tag_with_a_release_is_refused() {
    let mut s = with_repo();
    act(&mut s, Action::NewRelease);
    press(&mut s, "v0.2.0<Enter>");
    let taken = TagLook {
        exists: true,
        release: Some((false, String::new())),
    };
    let look = DataKey::TagLook(ghtui(), "v0.2.0".into());
    fixtures::fetched(&mut s, look, Data::from(taken));
    let sent = press(&mut s, "<C-s>");
    assert_eq!(sent, []);
    assert_eq!(
        fixtures::composer(&mut s).sent.error(),
        Some("v0.2.0 has a release already")
    );
}

/// `,w` on an issue lists GitHub's choices with the current one marked;
/// the one chosen is sent, and the subscription read until it shows it.
#[test]
fn a_thread_is_unsubscribed_and_followed() {
    let mut s = with_issue();
    let of = Watched::Thread(ghtui(), 14);
    let cmds = act(&mut s, Action::Watch);
    assert!(
        fixtures::asks(&cmds, &DataKey::Subscription(of.clone())),
        "{cmds:?}"
    );
    let now = Data::from(fixtures::subscription());
    fetched(&mut s, DataKey::Subscription(of.clone()), now);
    let rows = picked(&s);
    assert!(rows[0].1.starts_with("current"), "{:?}", rows[0]);
    let sent = press(&mut s, "Unsub<Enter>");
    let work = crate::watch::Subscribe {
        of: of.clone(),
        id: crate::api::model::NodeId::new("I_sub"),
        state: SubscriptionState::Unsubscribed,
    };
    assert_eq!(sent, [fixtures::start(work.clone())]);
    let cmds = fixtures::done(&mut s, work, Ok(()));
    says(&s, "Unsubscribed from gold-silver-copper/ghtui#14");
    assert!(
        fixtures::asks(&cmds, &DataKey::Subscription(of.clone())),
        "{cmds:?}"
    );
    let shown = Subscription {
        state: Some(SubscriptionState::Unsubscribed),
        ..fixtures::subscription()
    };
    fetched(&mut s, DataKey::Subscription(of), Data::from(shown));
}

#[test]
fn a_file_too_large_to_load_does_not_block_other_gist_edits() {
    let mut s = with_gist();
    let mut gist = fixtures::gist();
    gist.files[1].size = 12_000_000;
    gist.files[1].truncated = true;
    gist.files[1].text = None;
    fetched(&mut s, DataKey::Gist(gist.id.clone()), Data::from(gist));
    press(&mut s, "ec");
    write(&mut s, "// edited");
    let sent = press(&mut s, "<C-s>");
    let updates = fixtures::jobs::<crate::gist::Update>(&sent);
    assert_eq!(updates.len(), 1, "{}", screen_text(&s));
    assert_eq!(
        updates[0].change.changed,
        [FileChange {
            was: "hello.rs".into(),
            now: Some(("hello.rs".into(), "// edited".into())),
        }]
    );
}

/// `,e` on your gist opens it as a form; saving sends only the file that
/// changed, and the gist's page follows.
#[test]
fn your_gist_is_edited_and_its_page_follows() {
    let mut s = with_gist();
    press(&mut s, "e");
    let route = Route::Gists(gists::EditGist {
        owner: "octocat".into(),
        id: "6cad326836d38bd3a7ae".into(),
    });
    assert_eq!(s.route(), Some(&route));
    let text = page_text(&s);
    assert!(
        text.contains("hello.rs") && text.contains("README.md"),
        "{text}"
    );
    press(&mut s, "c");
    fixtures::composer(&mut s)
        .input
        .move_cursor(CursorMove::Bottom);
    fixtures::composer(&mut s)
        .input
        .move_cursor(CursorMove::End);
    fixtures::composer(&mut s).input.insert_str("\n// more");
    let sent = press(&mut s, "<C-s>");
    let update = fixtures::sent::<crate::gist::Update>(&sent);
    let change = &update.change;
    assert_eq!(update.route, route);
    let text = "fn main() {\n    println!(\"hello\");\n}\n// more";
    assert_eq!(
        change.changed,
        [FileChange {
            was: "hello.rs".into(),
            now: Some(("hello.rs".into(), text.into())),
        }]
    );
    assert!(change.added.is_empty());
    fixtures::done(&mut s, update, Ok(()));
    let page = Route::Gists(gists::Gist {
        owner: Some("octocat".into()),
        id: "6cad326836d38bd3a7ae".into(),
    });
    assert_eq!(s.route(), Some(&page), "back on the gist");
    assert_eq!(s.screens.len(), 2, "the form isn't left behind");
}

/// Someone else's gist isn't yours to change: `,e` and `,D` say so.
#[test]
fn someone_elses_gist_says_why_it_cant_be_changed() {
    let mut s = with_gist();
    s.viewer = Some("hubot".into());
    press(&mut s, "D");
    says(&s, "It's @octocat's gist: only they can change it");
    assert!(s.overlay.is_none());
}

/// A new gist asks whether it's secret or public, as GitHub's buttons
/// do; deleting asks first, then your gists follow.
#[test]
fn a_gist_is_made_then_deleted() {
    let mut s = with_gist();
    act(&mut s, Action::NewGist);
    assert_eq!(s.route(), Some(&Route::Gists(gists::NewGist)));
    write(&mut s, "hi");
    press(&mut s, "<C-s>");
    let labels = ask_labels(&s);
    assert_eq!(labels, ["Create secret gist", "Create public gist"]);
    let sent = press(&mut s, "l<Enter>");
    let new = crate::api::gist::NewGist {
        description: String::new(),
        public: true,
        files: vec![("gistfile1.txt".into(), "hi".into())],
    };
    let create = crate::gist::Create {
        route: Route::Gists(gists::NewGist),
        new,
    };
    assert_eq!(sent, [fixtures::start(create.clone())]);
    let made = MadeGist {
        id: "aa5a315d61ae9438b18d".into(),
        owner: None,
    };
    fixtures::done(&mut s, create, Ok(made));
    assert_eq!(
        s.route(),
        Some(&Route::Gists(gists::Gist {
            owner: Some("octocat".into()),
            id: "aa5a315d61ae9438b18d".into(),
        }))
    );

    let mut s = with_gist();
    press(&mut s, "D");
    assert_eq!(overlay!(s, Ask).title, "Delete this gist?");
    let sent = press(&mut s, "<Enter>");
    let delete = crate::gist::Delete {
        id: "6cad326836d38bd3a7ae".into(),
        owner: "octocat".into(),
    };
    assert_eq!(sent, [fixtures::start(delete.clone())]);
    fixtures::done(&mut s, delete, Ok(()));
    assert_eq!(
        s.route(),
        Some(&Route::Gists(gists::Gists("octocat".into())))
    );
}

/// `,w` on a row of the repositories you watch is about that repository;
/// once it's changed, the list is fetched again with it.
#[test]
fn a_watched_repository_is_changed_from_its_row() {
    let mut s = super::screens::at(state(), Route::People(crate::route::people::Page::Watching));
    let of = Watched::Repo(RepoId::new("octocat", "Spoon-Knife"));
    let cmds = act(&mut s, Action::Watch);
    assert!(
        fixtures::asks(&cmds, &DataKey::Subscription(of.clone())),
        "{cmds:?}"
    );
    fetched(
        &mut s,
        DataKey::Subscription(of.clone()),
        Data::from(fixtures::subscription()),
    );
    let sent = press(&mut s, "Ignore<Enter>");
    let work = crate::watch::Subscribe {
        of,
        id: crate::api::model::NodeId::new("I_sub"),
        state: SubscriptionState::Ignored,
    };
    assert_eq!(sent, [fixtures::start(work.clone())]);
    fixtures::done(&mut s, work, Ok(()));
}

#[test]
fn renaming_a_truncated_gist_file_never_writes_its_prefix() {
    use crate::ui::{form::Row, page::Link};
    let mut s = with_gist();
    let mut gist = fixtures::gist();
    gist.files[0].truncated = true;
    let prefix = gist.files[0].text.clone().unwrap();
    fetched(&mut s, DataKey::Gist(gist.id.clone()), Data::from(gist));
    press(&mut s, "e");
    fixtures::select_link(&mut s, &Link::Form(Row::Rename(0)));
    press(&mut s, "<Enter><C-u>big.rs<Enter>");
    let screen = screen_text(&s);
    assert!(screen.contains("Too big for GitHub's API"), "{screen}");
    let cmds = press(&mut s, "<C-s>");
    for update in fixtures::jobs::<crate::gist::Update>(&cmds) {
        for file in update.change.changed {
            if let Some((_, text)) = file.now {
                assert_ne!(
                    text.trim_end(),
                    prefix.trim_end(),
                    "sent the truncated content"
                );
            }
        }
    }
}

fn generating_notes() -> (State, crate::release::Generate) {
    let mut s = with_repo();
    act(&mut s, Action::NewRelease);
    fetched(&mut s, DataKey::Tags(ghtui()), Data::from(fixtures::tags()));
    press(&mut s, "v9.0<Enter>");
    fetched(
        &mut s,
        DataKey::TagLook(ghtui(), "v9.0".into()),
        Data::from(TagLook {
            exists: false,
            release: None,
        }),
    );
    press(&mut s, "<Esc>");
    let cmds = crate::forms::row(&mut s, &crate::ui::form::Row::Notes);
    (s, fixtures::sent(&cmds))
}

#[test]
fn release_notes_finish_while_the_form_is_away() {
    let (mut s, job) = generating_notes();
    s.push(Route::code(ghtui()));
    fixtures::done(
        &mut s,
        job,
        Ok(crate::api::release::Notes {
            name: "v9.0".into(),
            body: "* A".into(),
        }),
    );
    act(&mut s, Action::Back);
    assert!(
        !page_text(&s).contains("GitHub is writing them"),
        "{}",
        page_text(&s)
    );
}

#[test]
fn generated_notes_go_to_the_form_that_asked_not_another_in_the_same_repo() {
    let (s, job) = generating_notes();
    let mut s = at(
        s,
        Route::Releases(releases::EditRelease {
            repo: ghtui(),
            tag: "v0.2.0".into(),
        }),
    );
    assert!(page_text(&s).contains("Scope names in hunk headers"));
    fixtures::done(
        &mut s,
        job,
        Ok(crate::api::release::Notes {
            name: "v9.0".into(),
            body: "New release changes".into(),
        }),
    );
    assert!(!page_text(&s).contains("New release changes"));
    assert!(page_text(&s).contains("Scope names in hunk headers"));
    act(&mut s, Action::Back);
    assert!(
        page_text(&s).contains("New release changes"),
        "{}",
        page_text(&s)
    );
}
