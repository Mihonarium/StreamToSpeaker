//! The engine: the one owner of where the sound plays. It takes the
//! model's commands in order on a thread of its own, runs each connect on
//! a thread that ends with it, follows Windows through the platform seam,
//! and turns what it knows into the model's snapshot.

pub mod cancel;
mod driver;
pub(crate) mod facts;
pub mod place;
pub(crate) mod place_driver;
pub mod signals;

pub use driver::{Engine, Opener};
pub(crate) use driver::delay_refusal;
