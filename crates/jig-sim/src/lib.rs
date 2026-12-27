#![forbid(unsafe_code)]
//! Simulation harness for jig: a real `jigd` and real `jig` client processes driven by synthetic
//! agents (swarm), killed with `SIGKILL` at random moments (crash storm), and a run on a real
//! project (see the `real` module).
//!
//! Everything lives under temporary directories; the real `~/.jig` and `~/jig-work` are never used.

pub mod agent;
pub mod audit;
pub mod batch_bench;
pub mod bins;
pub mod cmd;
pub mod crash;
pub mod culprit_bench;
pub mod daemon;
pub mod overlap;
pub mod real;
pub mod rng;
pub mod rpc;
pub mod stats;
pub mod swarm;
pub mod synth;
pub mod tight;
pub mod verify_swarm;
