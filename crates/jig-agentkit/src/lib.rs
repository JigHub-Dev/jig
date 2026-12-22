#![forbid(unsafe_code)]
//! What jig installs in a working folder so that any agent uses it well without being told (contract F6 §1):
//! instruction text, the skill, Claude Code hooks, the Cursor rule and the reader of shell command lines they rely on.
//! Pure functions over text: nothing here touches the disk, a server or a model.

pub mod cursor;
pub mod gitcmd;
pub mod hooks;
pub mod scope;
pub mod settings;
pub mod shell;
pub mod texts;

pub use settings::{AgentKitSettings, Lang};
