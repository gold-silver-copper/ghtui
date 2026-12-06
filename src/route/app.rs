//! ghtui's own pages: Home.

use super::{Family, Route, Target, Url};
use crate::browse::{Build, Width};
use crate::chrome::Chrome;
use crate::data::DataKey;
use crate::state::State;
use crate::ui::pages;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Page {
    Home,
}

pub use Page::*;

impl Family for Page {
    fn url(&self) -> String {
        format!("{}/", pages::url::base())
    }

    fn title(&self) -> String {
        "Home".to_owned()
    }

    fn up(&self, _: &State) -> Option<Route> {
        None
    }

    /// Home's are its sections', the state's ([`State::needs`]).
    fn needs(&self) -> Vec<DataKey> {
        Vec::new()
    }

    fn width(&self) -> Width {
        Width::Lists
    }

    fn chrome(&self, _: &State, c: &mut Chrome) {
        c.crumb(&self.title(), None);
    }

    fn build(&self, b: Build<'_>, page: &mut crate::ui::page::Page) {
        let sections: Vec<pages::HomeSection<'_>> = (b.state.home.iter())
            .map(|s| pages::HomeSection {
                title: &s.title,
                search: s.search.as_ref().map(|q| pages::SectionSearch {
                    kind: q.kind,
                    query: &q.query,
                    rows: q.rows,
                    results: b.get(&q.key()),
                }),
            })
            .collect();
        pages::home(page, &sections, b.cx.icons, b.cx.now);
    }
}

pub(super) fn parse(url: &Url<'_>) -> Option<Target> {
    matches!(url.segments, [] | ["dashboard"]).then_some(Target::Page(Route::App(Home)))
}

#[cfg(test)]
pub(crate) fn arb() -> impl proptest::strategy::Strategy<Value = Route> {
    proptest::strategy::Just(Route::App(Home))
}
