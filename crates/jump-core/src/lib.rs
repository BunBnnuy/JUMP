//! JUMP core: native Windows control (capture, input, windows, apps, state).

pub mod apps;
pub mod capture;
pub mod clipboard;
pub mod control;
pub mod controller;
pub mod display;
pub mod dpi;
pub mod encode;
pub mod error;
pub mod input;
pub mod keymap;
pub mod overlay;
pub mod state;
pub mod types;
pub mod uia;
pub mod util;
pub mod windowing;

pub use controller::{Controller, ScreenMark};
pub use error::{JumError, Result};
pub use input::InputOwnership;
pub use types::*;
