//! Built-in service contracts: the build-time static contract table and the Lua contract
//! manifest assembled from `preset/types/mare/services/contracts/`.

mod contract_files;
mod service_contracts_lua;
mod static_contracts;

use std::sync::Arc;

#[cfg(not(debug_assertions))]
use crate::runtime_archive;

/// Build-time validated static built-in service contracts cached once per process behind shared
/// `Arc`s so startup, reloads, and child hosts materialize contracts directly from compile-time
/// data without runtime deflate decompression, JSON parsing, or schema re-validation.
pub fn builtin_service_contracts()
-> mlua::Result<Arc<std::collections::BTreeMap<String, Arc<mare_kernel::ServiceContract>>>> {
    type SharedContracts = Arc<std::collections::BTreeMap<String, Arc<mare_kernel::ServiceContract>>>;
    static CACHED: std::sync::OnceLock<SharedContracts> = std::sync::OnceLock::new();
    Ok(Arc::clone(CACHED.get_or_init(|| Arc::new(static_contracts::materialize()))))
}

/// Built-in service method and event contracts as a loadable Lua chunk: precompiled Lua 5.5
/// bytecode in release builds (compiled at build time in `build.rs`), live source text in debug
/// builds.
#[cfg(test)]
pub fn service_contracts_chunk() -> std::borrow::Cow<'static, [u8]> {
    #[cfg(not(debug_assertions))]
    {
        std::borrow::Cow::Borrowed(include_bytes!(concat!(env!("OUT_DIR"), "/bytecode/service_contracts.luac")))
    }
    #[cfg(debug_assertions)]
    {
        std::borrow::Cow::Owned(service_contracts_lua().into_owned().into_bytes())
    }
}

/// Built-in service method and event contracts, loaded by the host before plugin activation.
pub fn service_contracts_lua() -> std::borrow::Cow<'static, str> {
    #[cfg(not(debug_assertions))]
    {
        static CACHED: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        std::borrow::Cow::Borrowed(CACHED.get_or_init(build_service_contracts_lua).as_str())
    }
    #[cfg(debug_assertions)]
    {
        std::borrow::Cow::Owned(build_service_contracts_lua())
    }
}

fn build_service_contracts_lua() -> String {
    // one manifest from the per-service files: schema.lua's helpers and expanded protocol
    // components are passed to each contract file as `(S, C)`
    let components = mare_kernel::contracts::protocol_components_lua();
    #[cfg(not(debug_assertions))]
    let (schema, parts) = {
        let mut archive = runtime_archive::extract_all();
        let schema = archive
            .remove("types/mare/services/contracts/schema.lua")
            .expect("missing contracts/schema.lua in runtime archive");
        let parts: Vec<String> = contract_files::CONTRACT_FILES
            .iter()
            .map(|file| {
                archive
                    .remove(&format!("types/mare/services/contracts/{file}"))
                    .unwrap_or_else(|| panic!("missing contracts/{file} in runtime archive"))
            })
            .collect();
        (schema, parts)
    };
    #[cfg(debug_assertions)]
    let (schema, parts) = {
        let root = std::path::Path::new(preset_dir!()).join("types/mare/services/contracts");
        let schema = std::fs::read_to_string(root.join("schema.lua")).expect("reading contracts/schema.lua");
        let parts: Vec<String> = contract_files::CONTRACT_FILES
            .iter()
            .map(|file| {
                std::fs::read_to_string(root.join(file)).unwrap_or_else(|e| panic!("reading contracts/{file}: {e}"))
            })
            .collect();
        (schema, parts)
    };
    service_contracts_lua::assemble(&schema, &components, &parts)
}

#[cfg(test)]
mod tests {
    #[test]
    fn service_contracts_chunk_matches_source_and_is_bytecode_in_release() {
        // Keep `contract_files::CONTRACT_FILES` in sync with `preset/types/mare/services/contracts/`.
        let contracts_dir =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("preset/types/mare/services/contracts");
        let mut on_disk: Vec<String> = std::fs::read_dir(&contracts_dir)
            .unwrap()
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                (name.ends_with(".lua") && name != "schema.lua").then_some(name)
            })
            .collect();
        on_disk.sort();
        let mut listed: Vec<String> = super::contract_files::CONTRACT_FILES.iter().map(|s| (*s).to_string()).collect();
        listed.sort();
        assert_eq!(listed, on_disk, "CONTRACT_FILES must match preset/types/mare/services/contracts/");

        let chunk = super::service_contracts_chunk();
        #[cfg(not(debug_assertions))]
        assert!(
            chunk.starts_with(b"\x1bLua"),
            "release builds must embed precompiled Lua bytecode for @builtin/service-contracts"
        );

        let lua = mlua::Lua::new();
        let from_chunk: mlua::Value = lua.load(chunk.as_ref()).set_name("@builtin/service-contracts").eval().unwrap();
        let from_src: mlua::Value =
            lua.load(super::service_contracts_lua().as_ref()).set_name("@builtin/service-contracts").eval().unwrap();

        let parsed_chunk = mare_kernel::contracts::parse_contracts(&lua, from_chunk).unwrap();
        let parsed_src = mare_kernel::contracts::parse_contracts(&lua, from_src).unwrap();
        let parsed_builtin = super::builtin_service_contracts().unwrap();
        let parsed_builtin_plain: std::collections::BTreeMap<String, mare_kernel::ServiceContract> =
            parsed_builtin.iter().map(|(k, v)| (k.clone(), (**v).clone())).collect();
        assert_eq!(
            parsed_builtin_plain, parsed_src,
            "build-time pre-evaluated service contracts must match live Lua evaluation exactly"
        );
        let chunk_names: Vec<&str> = parsed_chunk.keys().map(String::as_str).collect();
        let src_names: Vec<&str> = parsed_src.keys().map(String::as_str).collect();
        assert_eq!(chunk_names, src_names);
        for (name, c_spec) in &parsed_chunk {
            let s_spec = &parsed_src[name];
            assert_eq!(c_spec.methods.len(), s_spec.methods.len(), "{name} methods len");
            assert_eq!(c_spec.events.len(), s_spec.events.len(), "{name} events len");
            for m in c_spec.methods.keys() {
                assert!(s_spec.methods.contains_key(m), "{name}.{m} missing in source");
            }
            for e in c_spec.events.keys() {
                assert!(s_spec.events.contains_key(e), "{name} event {e} missing in source");
            }
        }
    }
}
