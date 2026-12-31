//! Dockerfile parsing and the other pure rules of `tug build`: no I/O, no locks.

pub mod args;
pub mod expand;
pub mod parser;

pub use parser::{CmdLine, CopyArgs, Dockerfile, HealthArgs, Instruction, Kind, ParseError, Stage, parse};
