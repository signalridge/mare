//! Process-level frontends against the real binary: `--rpc` (stdlib Python client), ACP over
//! stdio, the headless `--json` event contract, and terminal restore under a PTY.

use std::io::BufReader;
use std::process::{Command, Stdio};

use crate::common::*;
use serde_json::{Value, json};

mod acp;
mod doctor;
mod headless;
mod rpc;
mod rpc_lifecycle;
mod signals;
mod terminal;

#[cfg(target_os = "linux")]
mod headless_pressure;

#[cfg(target_os = "linux")]
mod signals_process_trees;
