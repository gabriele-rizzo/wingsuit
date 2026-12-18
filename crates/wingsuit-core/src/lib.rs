//! Platform-independent core of Wingsuit.
//!
//! - [`ui`]: a snapshot of the target window's accessibility tree, rendered as
//!   compact text for the model.
//! - [`action`]: the one-action-per-line language the model answers in, so each
//!   action can run as soon as its line has streamed in.

pub mod grid;
pub mod action;
pub mod fuzzy;
pub mod look;
pub mod pointer;
pub mod reflex;
pub mod safety;
pub mod stop;
pub mod ui;
pub mod vision;

pub use action::{Action, Outcome, ParseError, Target, parse_line};
pub use ui::{FieldText, Rect, Resolved, Snapshot, UiNode};
