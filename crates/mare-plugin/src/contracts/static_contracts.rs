//! Compile-time service contract data (`$OUT_DIR/builtin_contracts.rs`) and its materialization
//! into shared [`ServiceContract`]s.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use mare_kernel::ServiceContract;
use mare_kernel::contracts::{
    Access, CallbackSpec, CapabilitySpec, ErrorSpec, EventDelivery, EventMode, EventOnError, EventReach, EventRetain,
    EventScope, EventSpec, Expose, MethodProvider, MethodSpec, NamedTypeSpec, ReleaseOn, Scope,
};
use serde_json::{Map, Number, Value as Json};

#[derive(Clone, Copy)]
#[allow(dead_code)]
pub(super) enum StaticJson {
    Null,
    Bool(bool),
    I64(i64),
    U64(u64),
    F64(u64),
    Str(&'static str),
    Array(&'static [u32]),
    Object(&'static [(&'static str, u32)]),
}

#[derive(Clone, Copy)]
#[allow(dead_code)]
pub(super) enum StaticEventRetain {
    Last,
    Key { key: &'static str, cleared_by: &'static str },
}

pub(super) struct StaticCallbackSpec {
    pub luals: &'static str,
    pub params: u32,
    pub order: &'static [&'static str],
    pub result: u32,
    pub update: Option<u32>,
    pub optional: bool,
}

pub(super) struct StaticErrorSpec {
    pub doc: &'static str,
    pub data: Option<u32>,
}

pub(super) struct StaticCapabilitySpec {
    pub method: &'static str,
    pub doc: &'static str,
}

pub(super) struct StaticNamedTypeSpec {
    pub class: &'static str,
    pub doc: Option<&'static str>,
    pub schema: u32,
    pub required: Option<&'static [&'static str]>,
    pub lua_fields: &'static [(&'static str, &'static str)],
}

pub(super) struct StaticMethodSpec {
    pub doc: &'static str,
    pub expose: Expose,
    pub provider: MethodProvider,
    pub access: Access,
    pub access_declared: bool,
    pub scope: Scope,
    pub params: u32,
    pub order: &'static [&'static str],
    pub rest: bool,
    pub result: u32,
    pub lua_result: Option<&'static [&'static str]>,
    pub registration: bool,
    pub registration_context: bool,
    pub optional: bool,
    pub callbacks: &'static [(&'static str, &'static str)],
    pub remote_callbacks: &'static [(&'static str, StaticCallbackSpec)],
    pub errors: Option<&'static [&'static str]>,
    pub poisoned: Option<bool>,
    pub confined: bool,
    pub baseline: bool,
    pub host_local: bool,
    pub host_anchor: bool,
    pub replace_key: Option<&'static str>,
    pub remote_identifier_key: Option<&'static str>,
    pub release_on: ReleaseOn,
    pub updates_viewport: bool,
    pub viewer_read: bool,
    pub require_explicit_scope: bool,
    pub requires_capabilities: &'static [&'static str],
    pub project_scoped: bool,
    pub lua_unchecked: bool,
    pub history_result: bool,
    pub lua_kind_errors: bool,
    pub lua_async: bool,
    pub lua_sync: bool,
}

pub(super) struct StaticEventProjection {
    pub codec: Option<&'static str>,
    pub token_fields: &'static [&'static str],
    pub cancel_arg: Option<usize>,
}

pub(super) struct StaticEventSpec {
    pub name: &'static str,
    pub short_name: &'static str,
    pub root: &'static str,
    pub owner: &'static str,
    pub doc: &'static str,
    pub data: u32,
    pub has_data_schema: bool,
    pub mode: EventMode,
    pub expose: EventReach,
    pub scope: EventScope,
    pub delivery: EventDelivery,
    pub ignorable: bool,
    pub retain: Option<StaticEventRetain>,
    pub on_error: EventOnError,
    pub affirmative: bool,
    pub join_ask_reasons: bool,
    pub authority_service: Option<&'static str>,
    pub example: Option<u32>,
    pub result: Option<u32>,
    pub emitters: &'static [&'static str],
    pub projection: StaticEventProjection,
}

pub(super) struct StaticServiceContract {
    pub required: &'static [&'static str],
    pub optional: &'static [&'static str],
    pub doc: Option<&'static str>,
    pub methods: &'static [(&'static str, StaticMethodSpec)],
    pub errors: &'static [(&'static str, StaticErrorSpec)],
    pub essential: bool,
    pub poisoned_allow: Option<&'static [&'static str]>,
    pub owner: Option<&'static str>,
    pub events: &'static [(&'static str, StaticEventSpec)],
    pub capabilities: &'static [(&'static str, StaticCapabilitySpec)],
    pub types: &'static [(&'static str, StaticNamedTypeSpec)],
}

include!(concat!(env!("OUT_DIR"), "/builtin_contracts.rs"));

fn to_json(id: u32) -> Json {
    match JSON_POOL[id as usize] {
        StaticJson::Null => Json::Null,
        StaticJson::Bool(b) => Json::Bool(b),
        StaticJson::I64(i) => Json::Number(i.into()),
        StaticJson::U64(u) => Json::Number(u.into()),
        StaticJson::F64(bits) => Json::Number(Number::from_f64(f64::from_bits(bits)).expect("finite static json")),
        StaticJson::Str(s) => Json::String(s.to_owned()),
        StaticJson::Array(ids) => {
            let mut out = Vec::with_capacity(ids.len());
            for &cid in ids {
                out.push(to_json(cid));
            }
            Json::Array(out)
        }
        StaticJson::Object(entries) => {
            let mut out = Map::with_capacity(entries.len());
            for &(k, cid) in entries {
                out.insert(k.to_owned(), to_json(cid));
            }
            Json::Object(out)
        }
    }
}

fn str_vec(items: &[&str]) -> Vec<String> {
    items.iter().map(|&s| s.to_owned()).collect()
}

pub(super) fn materialize() -> BTreeMap<String, Arc<ServiceContract>> {
    let mut out = BTreeMap::new();
    for &(name, ref c) in BUILTIN_CONTRACTS {
        let methods = c
            .methods
            .iter()
            .map(|&(mname, ref m)| {
                let callbacks = m.callbacks.iter().map(|&(k, v)| (k.to_owned(), v.to_owned())).collect();
                let remote_callbacks = m
                    .remote_callbacks
                    .iter()
                    .map(|&(k, ref rc)| {
                        (
                            k.to_owned(),
                            CallbackSpec {
                                luals: rc.luals.to_owned(),
                                params: to_json(rc.params),
                                order: str_vec(rc.order),
                                result: to_json(rc.result),
                                update: rc.update.map(to_json),
                                optional: rc.optional,
                            },
                        )
                    })
                    .collect();
                (
                    mname.to_owned(),
                    MethodSpec {
                        doc: m.doc.to_owned(),
                        expose: m.expose,
                        provider: m.provider,
                        access: m.access,
                        access_declared: m.access_declared,
                        scope: m.scope,
                        params: to_json(m.params),
                        order: str_vec(m.order),
                        rest: m.rest,
                        result: to_json(m.result),
                        lua_result: m.lua_result.map(str_vec),
                        registration: m.registration,
                        registration_context: m.registration_context,
                        optional: m.optional,
                        callbacks,
                        remote_callbacks,
                        errors: m.errors.map(str_vec),
                        poisoned: m.poisoned,
                        confined: m.confined,
                        baseline: m.baseline,
                        host_local: m.host_local,
                        host_anchor: m.host_anchor,
                        replace_key: m.replace_key.map(str::to_owned),
                        remote_identifier_key: m.remote_identifier_key.map(str::to_owned),
                        release_on: m.release_on,
                        updates_viewport: m.updates_viewport,
                        viewer_read: m.viewer_read,
                        require_explicit_scope: m.require_explicit_scope,
                        requires_capabilities: str_vec(m.requires_capabilities),
                        project_scoped: m.project_scoped,
                        lua_unchecked: m.lua_unchecked,
                        history_result: m.history_result,
                        lua_kind_errors: m.lua_kind_errors,
                        lua_async: m.lua_async,
                        lua_sync: m.lua_sync,
                    },
                )
            })
            .collect();
        let errors = c
            .errors
            .iter()
            .map(|&(k, ref e)| (k.to_owned(), ErrorSpec { doc: e.doc.to_owned(), data: e.data.map(to_json) }))
            .collect();
        let events = c
            .events
            .iter()
            .map(|&(k, ref ev)| {
                (
                    k.to_owned(),
                    EventSpec {
                        name: ev.name.to_owned(),
                        short_name: ev.short_name.to_owned(),
                        root: ev.root.to_owned(),
                        owner: ev.owner.to_owned(),
                        doc: ev.doc.to_owned(),
                        data: to_json(ev.data),
                        has_data_schema: ev.has_data_schema,
                        mode: ev.mode,
                        expose: ev.expose,
                        scope: ev.scope,
                        delivery: ev.delivery,
                        ignorable: ev.ignorable,
                        retain: ev.retain.map(|r| match r {
                            StaticEventRetain::Last => EventRetain::Last,
                            StaticEventRetain::Key { key, cleared_by } => {
                                EventRetain::Key { key: key.to_owned(), cleared_by: cleared_by.to_owned() }
                            }
                        }),
                        on_error: ev.on_error,
                        affirmative: ev.affirmative,
                        join_ask_reasons: ev.join_ask_reasons,
                        authority_service: ev.authority_service.map(str::to_owned),
                        example: ev.example.map(to_json),
                        result: ev.result.map(to_json),
                        emitters: str_vec(ev.emitters),
                        projection: mare_kernel::contracts::EventProjection {
                            codec: ev.projection.codec.map(str::to_owned),
                            token_fields: str_vec(ev.projection.token_fields),
                            cancel_arg: ev.projection.cancel_arg,
                        },
                    },
                )
            })
            .collect();
        let capabilities = c
            .capabilities
            .iter()
            .map(|&(k, ref cap)| {
                (k.to_owned(), CapabilitySpec { method: cap.method.to_owned(), doc: cap.doc.to_owned() })
            })
            .collect();
        let types = c
            .types
            .iter()
            .map(|&(k, ref ty)| {
                (
                    k.to_owned(),
                    NamedTypeSpec {
                        class: ty.class.to_owned(),
                        doc: ty.doc.map(str::to_owned),
                        schema: to_json(ty.schema),
                        required: ty.required.map(str_vec),
                        lua_fields: ty.lua_fields.iter().map(|&(fk, fv)| (fk.to_owned(), fv.to_owned())).collect(),
                    },
                )
            })
            .collect();
        out.insert(
            name.to_owned(),
            Arc::new(ServiceContract {
                required: str_vec(c.required),
                optional: str_vec(c.optional),
                doc: c.doc.map(str::to_owned),
                methods,
                errors,
                essential: c.essential,
                poisoned_allow: c.poisoned_allow.map(|s| s.iter().map(|&v| v.to_owned()).collect::<BTreeSet<_>>()),
                owner: c.owner.map(str::to_owned),
                events,
                capabilities,
                types,
            }),
        );
    }
    out
}
