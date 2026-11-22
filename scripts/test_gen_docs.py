"""Self-test of scripts/gen_docs.py's Lua API page: service methods are documented under their
ctx field, and a changed or added method makes --check report the page stale."""

import json
import shutil
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import gen_docs  # noqa: E402

PAGE = "docs/en/extend/lua-api.md"
USAGE = "mare/services/usage.gen.lua"
DOC = "--- Latest subscription quota per provider (the llm/rate-limits event)."


class LuaApiPageTests(unittest.TestCase):
    def setUp(self):
        self.preset = gen_docs.PRESET
        self.tmp = tempfile.TemporaryDirectory()
        shutil.copytree(self.preset / "types", Path(self.tmp.name) / "types")
        gen_docs.PRESET = Path(self.tmp.name)

    def tearDown(self):
        gen_docs.PRESET = self.preset
        self.tmp.cleanup()

    def edit(self, old, new):
        path = gen_docs.PRESET / "types" / USAGE
        text = path.read_text(encoding="utf-8")
        self.assertEqual(text.count(old), 1, old)
        path.write_text(text.replace(old, new), encoding="utf-8")

    def page(self):
        return gen_docs.gen_lua_api("en")

    def test_generated_service_methods_are_documented_and_current(self):
        page = self.page()
        self.assertIn(
            "| `ctx.usage:rate_limits()` | Latest subscription quota per provider (the llm/rate-limits event). |",
            page,
        )
        self.assertIn("## ctx.theme", page)
        self.assertIn("| `ctx:get(name)` |", page)
        self.assertEqual(gen_docs.stale_pages({PAGE: page}), [])

    def test_a_changed_method_doc_makes_the_page_stale(self):
        self.edit(DOC, "--- Quota per provider, changed.")
        page = self.page()
        self.assertIn("| `ctx.usage:rate_limits()` | Quota per provider, changed. |", page)
        self.assertEqual(gen_docs.stale_pages({PAGE: page}), [PAGE])

    def test_an_added_method_makes_the_page_stale(self):
        self.edit("function M:rate_limits() end", "function M:rate_limits() end\n\n--- New.\nfunction M:added(x) end")
        page = self.page()
        self.assertIn("| `ctx.usage:added(x)` | New. |", page)
        self.assertEqual(gen_docs.stale_pages({PAGE: page}), [PAGE])


class EventReferencePageTests(unittest.TestCase):
    def setUp(self):
        self.registry = gen_docs.EVENT_REGISTRY
        self.tmp = tempfile.TemporaryDirectory()
        copy = Path(self.tmp.name) / "event_registry.rs"
        copy.write_text(self.registry.read_text(encoding="utf-8"), encoding="utf-8")
        gen_docs.EVENT_REGISTRY = copy
        self.catalog = json.loads(
            (Path(__file__).resolve().parent.parent / "crates/mare-protocol/schema.json").read_text(encoding="utf-8")
        )
        self.events = gen_docs.contract_event_catalog(str(gen_docs.ROOT / "target/debug/mare"))

    def tearDown(self):
        gen_docs.EVENT_REGISTRY = self.registry
        self.tmp.cleanup()

    def test_generated_events_page_documents_registry_and_detects_staleness(self):
        self.assertIn("turn/started", gen_docs.event_payload_schemas(self.catalog))
        page = gen_docs.gen_events(self.catalog, "en", self.events)
        self.assertIn("| `revision` |", page.split("### `approval/changed`", 1)[1].split("###", 1)[0])
        self.assertIn("### `turn/started`", page)
        self.assertIn("`emit`", page)
        self.assertIn("`required`", page)
        self.assertIn('"turn_id": "t-1"', page)
        events_page = "docs/en/reference/events.md"
        if (gen_docs.ROOT / events_page).exists():
            self.assertEqual(gen_docs.stale_pages({events_page: page}), [])
            stale_copy = page.replace("Agent turn started.", "Agent turn started (edited).")
            self.assertEqual(gen_docs.stale_pages({events_page: stale_copy}), [events_page])

        src = gen_docs.EVENT_REGISTRY.read_text(encoding="utf-8")
        gen_docs.EVENT_REGISTRY.write_text(
            src.replace('doc: "Agent turn started.",', 'doc: "Agent turn started (changed).",', 1),
            encoding="utf-8",
        )
        updated = gen_docs.gen_events(self.catalog, "en", self.events)
        self.assertIn("Agent turn started (changed).", updated)
        if (gen_docs.ROOT / events_page).exists():
            self.assertEqual(gen_docs.stale_pages({events_page: updated}), [events_page])

if __name__ == "__main__":
    unittest.main()
