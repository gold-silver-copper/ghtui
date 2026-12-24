//! Fetching, refreshing and writing.

use super::*;

#[test]
fn duplicate_fetches_are_suppressed() {
    let mut state = state();
    let sections: Cmds = (state.home.iter())
        .map(|s| fetch(s.search.clone().unwrap().key()))
        .collect();
    assert_eq!(state.load_visible(false), sections);
    assert_eq!(state.load_visible(true), []);
    // Who you are is asked again until it's known.
    state.viewer = None;
    assert_eq!(state.load_visible(true), vec![Cmd::Api(Api::FetchViewer)]);
}

#[test]
fn cached_data_shows_while_fetching() {
    let mut state = state();
    let _ = state.push(Route::user("octocat"));
    update(
        &mut state,
        Msg::fetched_at(
            DataKey::Profile("octocat".into()),
            Ok(Data::from(fixtures::profile())),
            Some(0),
        ),
    );
    assert!(page(&state).page().lines[0].text().contains("The Octocat"));
    let busy = state.busy().unwrap_or_default();
    assert!(busy.starts_with("Refreshing · cached "), "{busy}");
}

#[test]
fn failed_refresh_keeps_cached_data() {
    let mut state = with_prs(2);
    let _ = state.load_visible(true);
    mine_failed(&mut state, ApiError::RateLimited(30));
    assert!(selected_text(&state).contains("PR 1"));
    let first = page(&state).page().lines[0].text();
    assert!(
        first.contains("Couldn't refresh") && first.contains("rate limited"),
        "{first}"
    );
}

/// One outage that fails each of the page's needs is said once.
#[test]
fn a_refresh_error_shared_by_needs_is_said_once() {
    let mut state = with_prs(2);
    let repos = state.home[2].search.clone().unwrap().key();
    let fetched = |result| Msg::fetched(repos.clone(), result);
    let none = SearchResults::Repos(crate::api::browse::Results::default());
    update(&mut state, fetched(Ok(Data::from(none))));
    let _ = state.load_visible(true);
    mine_failed(&mut state, ApiError::RateLimited(30));
    update(&mut state, fetched(Err(ApiError::RateLimited(30))));
    let first = page(&state).page().lines[0].text();
    assert_eq!(first.matches("rate limited").count(), 1, "{first}");
}

/// A review GitHub turned down whole changed nothing there, so what's
/// held stays fresh; one that went through makes it stale.
#[test]
fn only_a_review_that_went_through_counts_as_a_write() {
    let mut state = with_repo();
    let key = DataKey::Issue(ghtui(), 14);
    let _ = state.push(issue(14));
    let issue = Data::Issue(Some(Box::new(fixtures::issue())));
    fetched(&mut state, key.clone(), issue);
    let submit = crate::review::Submit {
        pr: PrRef::parse("o/r#1").unwrap(),
        head: crate::git::Oid::parse(&fixtures::pr_detail().head_oid).unwrap(),
        drafts: Vec::new(),
        event: crate::api::model::ReviewEvent::Approve,
        body: String::new(),
        seen: 0,
    };
    let mut outcome = crate::review::SubmitOutcome {
        error: Some("Couldn't reach the PR".into()),
        ..Default::default()
    };
    fixtures::done(&mut state, submit.clone(), Ok(outcome.clone()));
    assert_eq!(state.load_visible(false), Vec::new());
    outcome.accepted.push(1);
    fixtures::done(&mut state, submit, Ok(outcome));
    let refetch = refetch(key);
    assert!(state.load_visible(false).contains(&refetch));
}

#[test]
fn issue_comments_post_and_refresh() {
    let mut state = state();
    let _ = state.push(issue(14));
    let key = DataKey::Issue(ghtui(), 14);
    press(&mut state, "c");
    assert!(state.overlay.is_none(), "nothing to comment on yet");
    issue_shows(&mut state, |_| {});
    press(&mut state, "c");
    let compose = overlay!(state, Compose);
    assert_eq!(
        compose.target.title(&state),
        "Comment on gold-silver-copper/ghtui#14"
    );
    press(&mut state, "Thanks!");
    let cmds = press(&mut state, "<C-s>");
    let comment = Change::Comment {
        subject: NodeId::new("I_14"),
        body: "Thanks!".into(),
    };
    let sent = vec![fixtures::change(comment, act::By::Compose)];
    assert_eq!(cmds, sent);
    let cmds = answer(&mut state, &sent, Ok(()));
    assert!(state.overlay.is_none());
    let refetch = refetch(key.clone());
    assert!(cmds.contains(&refetch), "{cmds:?}");
    // Another comment, posted while that fetch is on its way: the fetch
    // may miss it, so the page is fetched again once it lands.
    let cmds = answer(&mut state, &sent, Ok(()));
    assert!(!cmds.contains(&refetch));
    let refetch = vec![refetch];
    let issue = || Data::Issue(Some(Box::new(fixtures::issue())));
    assert_eq!(fetched(&mut state, key.clone(), issue()), refetch);
    assert_eq!(fetched(&mut state, key, issue()), Vec::new(), "only once");
}

/// The fresh copy of a cached list, with a new issue on top, keeps the
/// selection on the issue you picked.
#[test]
fn a_fresh_copy_keeps_the_selected_issue() {
    let mut state = state();
    let _ = state.push(issues("is:open"));
    let (kind, query) = route(&state).search().unwrap();
    let key = DataKey::Search(kind, query);
    let list = |numbers: &[u64]| {
        Data::from(SearchResults::Issues(fixtures::page(
            numbers.len() as u64,
            numbers
                .iter()
                .map(|&n| fixtures::issue_summary(n, Status::Issue(IssueState::Open)))
                .collect(),
            None,
        )))
    };
    update(
        &mut state,
        Msg::fetched_at(key.clone(), Ok(list(&[14, 11, 8])), Some(0)),
    );
    while !selected_text(&state).contains("Issue 11") {
        press(&mut state, "<Down>");
    }
    fetched(&mut state, key, list(&[20, 14, 11, 8]));
    let text = selected_text(&state);
    assert!(text.contains("Issue 11"), "{text}");
}

/// Editing the comment you selected keeps it selected, and the view on
/// it, when the fresh copy arrives.
#[test]
fn an_edited_comment_stays_selected() {
    let mut s = with_repo();
    s.size = (100, 12);
    let _ = s.push(issue(14));
    let key = DataKey::Issue(ghtui(), 14);
    let mut issue = fixtures::issue();
    update(
        &mut s,
        Msg::fetched_at(
            key.clone(),
            Ok(Data::Issue(Some(Box::new(issue.clone())))),
            Some(0),
        ),
    );
    let Screen::Page(p) = s.screen_mut() else { panic!("not on a page") };
    let page_ = p.page();
    let at = |i: &crate::ui::page::Item| page_.lines[i.start].text().contains("hubot");
    let n = page_.items.iter().position(at).unwrap();
    (p.selected, p.scroll) = (Some(n), page_.items[n].start);
    let top = |s: &State| page(s).page().lines[page(s).scroll].text();
    let before = (selected_text(&s), top(&s));
    issue.body.push_str("\n\nEdited.");
    issue.first_comment().unwrap().body = "Edited.".into();
    fetched(&mut s, key, Data::Issue(Some(Box::new(issue))));
    assert_eq!((selected_text(&s), top(&s)), before);
}

/// A failed refresh puts its banner above the cached copy without
/// moving what you scrolled to.
#[test]
fn a_failed_refresh_keeps_the_view() {
    let mut state = with_prs(40);
    for _ in 0..25 {
        press(&mut state, "<Down>");
    }
    let top = |state: &State| {
        let p = page(state);
        p.page().lines[p.scroll].text()
    };
    let before = top(&state);
    assert!(page(&state).scroll > 0, "scrolled");
    let _ = state.load_visible(true);
    mine_failed(&mut state, ApiError::RateLimited(30));
    assert!(
        page(&state).page().lines[0]
            .text()
            .contains("Couldn't refresh")
    );
    assert_eq!(top(&state), before);
}

/// A pull request comes twice from one fetch, the second time with how
/// far behind it is. A refresh stops that fetch, so what it still sent
/// comes before the refresh's answer (see the runtime's
/// `a_refresh_ends_the_requests_before_it`), which is what stays.
#[test]
fn a_refresh_is_not_undone_by_the_fetch_before_it() {
    let mut s = pr_with(|d| d.behind_by = None);
    let cmds = press(&mut s, "r");
    assert!(fixtures::asks_pr(&cmds, &pr()), "{cmds:?}");
    pr_shows(&mut s, |d| d.behind_by = Some(2));
    pr_shows(&mut s, |d| d.state = PrState::Closed);
    press(&mut s, "x");
    assert_eq!(ask_labels(&s), ["Reopen"]);
}

#[test]
fn ctrl_c_while_posting_keeps_the_comment_in_flight() {
    let mut s = issue_with(|_| {});
    press(&mut s, "c");
    press(&mut s, "Thanks!");
    let sent = press(&mut s, "<C-s>");
    assert_eq!(sent.len(), 1);
    press(&mut s, "<C-c>");
    assert!(!s.quit);
    assert!(
        press(&mut s, "<C-s>").is_empty(),
        "a second ctrl-s must not post the comment twice"
    );
    answer(&mut s, &sent, Ok(()));
    assert!(s.overlay.is_none(), "composer should close once posted");
}

#[test]
fn text_from_the_editor_gains_no_blank_line() {
    let mut s = issue_with(|_| {});
    press(&mut s, "cLGTM");
    let edited = Msg::Edited(crate::review::EditPurpose::Compose, Ok("LGTM\n".into()));
    update(&mut s, edited);
    assert_eq!(fixtures::composer(&mut s).text(), "LGTM");
}
