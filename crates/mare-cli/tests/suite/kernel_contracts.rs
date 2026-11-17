use super::{Origin, kernel, src, src_at};

#[tokio::test]
async fn redeclaring_a_builtin_contract_rejects_only_the_offending_plugin() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let k = kernel();
            let bad = src("bad-schema", r#"return { name = "bad-schema", contracts = { svc = {} } }"#);
            let error = k.load_def(&bad).err().expect("the plugin must not redeclare the built-in contract");
            let error = error.to_string();
            assert!(error.contains("bad-schema") && error.contains("svc"), "{error}");
            let unrelated = src("schema", r#"return { name = "schema", contracts = { example = {} } }"#);
            let provider = src_at(
                "builtin-svc",
                Origin::Builtin,
                r#"return { name = "builtin-svc", provide = { "svc" }, cordis = true, apply = function(ctx)
                    local Svc = require("cordis").class("Svc", mare.Service)
                    function Svc:constructor(c) Svc.super.constructor(self, c, "svc") end
                    function Svc:run() return "ok" end
                    ctx:plugin(Svc)
                end }"#,
            );
            k.set_defs(vec![k.load_def(&unrelated).unwrap(), k.load_def(&provider).unwrap()]);
            k.start().await.unwrap();
            // the built-in's service is admitted and reachable (an unrelated plugin's contracts
            // do not refuse it)
            let svc = k.service("svc").expect("svc is provided");
            k.lua().globals().set("__builtin_svc", svc).unwrap();
            assert_eq!(k.lua().load("return __builtin_svc:run()").eval::<String>().unwrap(), "ok");
        })
        .await;
}
