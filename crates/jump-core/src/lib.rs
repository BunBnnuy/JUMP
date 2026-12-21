//! JUPM core: control nativo de Windows (captura, input, ventanas, apps, estado).

pub mod apps;
pub mod capture;
pub mod clipboard;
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
pub use types::*;
