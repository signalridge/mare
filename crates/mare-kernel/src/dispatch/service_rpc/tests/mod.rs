//! Tests of the service RPC export surface, one file per submodule concern.
use std::collections::BTreeMap;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use mlua::{Function, Lua, Table, Value};
use serde_json::{Value as Json, json};
use tokio_util::sync::CancellationToken;

use crate::{Kernel, ServiceContract};

use super::*;
use super::{callbacks::*, export_call::*, exports::*, registration::*};

mod export_call;
mod exports;
mod registration;
mod requirements;
