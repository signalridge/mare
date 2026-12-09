use super::{kernel, lua, src};

// The old "follow a service by name" tests went with that ctx method (its native form is
// ctx:inject({ name }, fn)). Stack-only cases (moves to a shadowing provider and back, returns to
// the original provider, rebinds without restarting, a rejected replacement before watchers) have
// no single-slot counterpart. Following the provider is covered by
// ports.rs a_replaced_provider_disposes_its_dependents_first_and_restarts_them_on_the_new_one;
// rapid replacements, in-flight cleanup and a failed restart under churn are to be ported as
// inject-shaped dependent tests (T3b).

#[test]
fn service_contract_declarations_are_strict() {
    let k = kernel();
    for code in [
        r#"return { name = "bad", contracts = { x = { required = "run" } } }"#,
        r#"return { name = "bad", contracts = { x = { required = { [2] = "run" } } } }"#,
        r#"return { name = "bad", contracts = { x = { required = { "run" }, optional = { "run" } } } }"#,
        r#"return { name = "bad", contracts = { x = { requred = { "run" } } } }"#,
    ] {
        let err = k.load_def(&src("bad", code)).err();
        assert!(err.is_some(), "must reject invalid contract: {code}");
    }
}

#[test]
fn builtin_llm_contract_covers_session_resume_fallbacks() {
    let lua = mlua::Lua::new();
    let contracts = lua.load(lua::service_contracts_lua().as_ref()).eval::<mlua::Table>().unwrap();
    let llm: mlua::Table = contracts.get("llm").unwrap();
    let methods: mlua::Table = llm.get("methods").unwrap();
    for method in ["get_selection", "restore_selection", "reset_session_model", "reset_session_effort"] {
        let spec: Option<mlua::Table> = methods.get(method).unwrap();
        let spec = spec.unwrap_or_else(|| panic!("llm service contract must require {method}"));
        assert!(!spec.get::<Option<bool>>("optional").unwrap().unwrap_or(false), "{method} must be required");
    }
}

#[tokio::test]
async fn duplicate_contract_providers_refuse_second_without_failing_first() {
    use crate::common::{TestEnv, local};

    local(async {
        let env = TestEnv::new().await;
        super::write_plugin(
            &env,
            "dup1",
            r#"return {
                name = "dup1",
                provide = { "dupsvc" },
                contracts = {
                    dupsvc = {
                        doc = "First provider",
                        methods = { ping = { doc = "ping", result = { type = "string" } } },
                    },
                },
                apply = function(ctx)
                    local cordis = require("cordis")
                    local S = cordis.class("Dup1Svc", mare.Service)
                    function S:constructor(sctx) S.super.constructor(self, sctx, "dupsvc") end
                    function S:ping() return "ok-dup1" end
                    ctx:plugin(S)
                end,
            }"#,
        );
        super::write_plugin(
            &env,
            "dup2",
            r#"return {
                name = "dup2",
                provide = { "dupsvc" },
                contracts = {
                    dupsvc = {
                        doc = "Second provider",
                        methods = { ping = { doc = "ping", result = { type = "string" } } },
                    },
                },
                apply = function(ctx)
                    local cordis = require("cordis")
                    local S = cordis.class("Dup2Svc", mare.Service)
                    function S:constructor(sctx) S.super.constructor(self, sctx, "dupsvc") end
                    function S:ping() return "ok-dup2" end
                    ctx:plugin(S)
                end,
            }"#,
        );
        let h = super::host(&env).await;
        use mlua::ObjectLike as _;
        let svc = h.service_table("dupsvc").unwrap_or_else(|| panic!("dupsvc missing: {:?}", h.kernel.problems()));
        let out: String = svc.call_method("ping", ()).unwrap();
        assert_eq!(out, "ok-dup1");
        let problems = h.kernel.problems();
        assert!(
            problems.iter().any(|p| p.contains("dup2") && p.contains("dup1")),
            "expected duplicate refusal problem: {problems:?}"
        );
        assert!(
            !problems.iter().any(|p| p.contains("multiple declared contracts")),
            "first provider must not fail with multiple declared contracts: {problems:?}"
        );
        h.shutdown().await;
    })
    .await;
}
