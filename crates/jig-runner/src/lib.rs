#![forbid(unsafe_code)]
//! The one executor of project commands (P16 §1): what `jigd` runs embedded and what `jig runner` runs on
//! another machine. It knows how to run a shell line in a folder and how to turn a verification job into
//! commands; it knows nothing about trunks, folders cards or the server.

pub mod affected;
mod area;
pub mod capture;
pub mod client;
pub mod exec;
pub mod job;
pub mod login;
pub mod queue;
pub mod redact;
pub mod remote;
pub mod retry;
pub mod shell;
pub mod tips;
pub mod worker;
