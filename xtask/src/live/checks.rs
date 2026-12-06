//! The checks, in the order they run. A check is a [`Check`]: a name,
//! what it shows, and a function that drives ghtui ([`Cx::ghtui`]), asks
//! GitHub ([`super::gh`]) and asks [`Cx::defer`] to undo what it made.
//!
//! [`Cx::ghtui`]: super::Cx::ghtui
//! [`Cx::defer`]: super::Cx::defer

use super::Check;

mod actions;
mod issue;
mod merging;
mod people;
mod pull;
mod release;

pub const ALL: &[Check] = &[
    issue::CHECK,
    pull::CHECK,
    release::CHECK,
    actions::CHECK,
    merging::SUGGESTION,
    people::CHECK,
];
