//! Wireless CarLife input. No CarPlay session, UI or source policy lives here.
pub(crate) mod bridge;
mod input;
pub(crate) use input::Controls;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum AttemptState {
    Running,
    Stopping,
    Superseded,
}
