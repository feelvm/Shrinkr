//! Screens of the desktop app. Every tool page shares one shape: the
//! files on the left, the settings that apply to them on the right, and
//! one action bar along the bottom that starts the job and then becomes
//! its progress + pause/cancel controls — so the button that starts a run
//! and the buttons that stop it never live in different places.

pub mod common;
pub mod convert;
pub mod history;
pub mod optimize;
pub mod shell;
pub mod shrink;

/// The page shown in the main area, picked from the navigation rail.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Page {
    Shrink,
    Convert,
    Optimize,
    History,
}
