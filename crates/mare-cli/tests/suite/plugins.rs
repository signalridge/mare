//! User plugins through the host: a two-layer plugin (`init.lua` + `lua/` modules) reloads its
//! modules (Neovim runtimepath style).

use crate::common::*;

#[tokio::test]
async fn reload_picks_up_edited_lua_modules() {
    local(async {
        let env = TestEnv::new().await;
        let pdir = env.config_dir().join("plugins/review");
        std::fs::create_dir_all(pdir.join("lua/review")).unwrap();
        std::fs::write(
            pdir.join("init.lua"),
            r#"return { name = "review", provide = { "review" }, apply = function(ctx)
                 ctx:provide("review", { run = function() return require("review.run").go() end })
               end }"#,
        )
        .unwrap();
        std::fs::write(pdir.join("lua/review/run.lua"), r#"return { go = function() return "v1" end }"#).unwrap();
        let h = env.host().user_plugins().build().await;
        global(&h, "R", h.kernel.service("review").unwrap());
        assert_eq!(eval::<String>(&h, "return R.run()").await, "v1");
        // a different mtime even on coarse filesystems
        let f = pdir.join("lua/review/run.lua");
        std::fs::write(&f, r#"return { go = function() return "v2!" end }"#).unwrap();
        let t = std::time::SystemTime::now() + std::time::Duration::from_secs(2);
        std::fs::File::options().write(true).open(&f).unwrap().set_modified(t).unwrap();
        h.kernel.reload(Some("review")).await.unwrap();
        global(&h, "R", h.kernel.service("review").unwrap());
        assert_eq!(eval::<String>(&h, "return R.run()").await, "v2!");
        h.shutdown().await;
    })
    .await
}
