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
                r#"return { name = "builtin-svc", provide = { "svc" }, apply = function(ctx)
                    ctx:provide("svc", { run = function() return "ok" end })
                    mare._builtin_svc = ctx:service("svc").run()
                end }"#,
            );
            k.set_defs(vec![k.load_def(&unrelated).unwrap(), k.load_def(&provider).unwrap()]);
            k.start().await.unwrap();
            assert_eq!(
                k.lua().globals().get::<mlua::Table>("mare").unwrap().get::<String>("_builtin_svc").unwrap(),
                "ok"
            );
        })
        .await;
}
