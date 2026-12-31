#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0

"""Regression tests for rule_drift.py."""

from __future__ import annotations

import json
import sys
import tempfile
import textwrap
import time
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import rule_drift  # noqa: E402


def write_crate(root: Path, name: str, files: dict[str, str]) -> None:
    crate = root / "crates" / name
    crate.mkdir(parents=True)
    (crate / "Cargo.toml").write_text(f'[package]\nname = "{name}"\nversion = "0.1.0"\n', encoding="utf-8")
    for rel, body in files.items():
        path = crate / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(textwrap.dedent(body), encoding="utf-8")


def counts(root: Path) -> dict[str, dict[str, int]]:
    return {crate: dict(c.counts) for crate, c in rule_drift.collect(root).items()}


class StripTestItemsTests(unittest.TestCase):
    def test_production_code_after_test_module_is_kept(self) -> None:
        text = textwrap.dedent(
            """\
            fn before() {}

            #[cfg(test)]
            mod tests {
                fn helper() {
                    let s = "}";
                }
            }

            fn after() { let x = 1; }
            """
        )
        stripped, modules = rule_drift.strip_test_items(text)
        self.assertIn("fn before", stripped)
        self.assertIn("fn after", stripped)
        self.assertNotIn("helper", stripped)
        self.assertEqual(modules, [])
        # Line numbers survive stripping.
        self.assertEqual(len(stripped.split("\n")), len(text.split("\n")))

    def test_a_test_support_module_is_test_code(self) -> None:
        text = textwrap.dedent(
            """\
            #[cfg(any(test, feature = "test-support"))]
            pub mod helpers {
                fn helper() {}
            }

            #[cfg(any(test, feature = "other"))]
            pub mod kept {
                fn production() {}
            }
            """
        )
        stripped, _ = rule_drift.strip_test_items(text)
        self.assertNotIn("helper", stripped)
        self.assertIn("production", stripped)

        stripped, modules = rule_drift.strip_test_items(
            '#[cfg(any(test, feature = "test-support"))]\npub mod test_utils;\nfn f() {}\n'
        )
        self.assertEqual(modules, ["test_utils"])
        self.assertIn("fn f", stripped)

    def test_nested_test_module_uses_its_own_indentation(self) -> None:
        text = textwrap.dedent(
            """\
            mod outer {
                #[cfg(test)]
                mod tests {
                    fn t() {}
                }
                pub fn kept() {}
            }
            """
        )
        stripped, _ = rule_drift.strip_test_items(text)
        self.assertIn("pub fn kept", stripped)
        self.assertNotIn("fn t()", stripped)

    def test_out_of_line_test_module_is_reported(self) -> None:
        stripped, modules = rule_drift.strip_test_items("#[cfg(test)]\nmod tests;\nfn f() {}\n")
        self.assertEqual(modules, ["tests"])
        self.assertIn("fn f", stripped)

    def test_attributes_between_cfg_and_item_are_stripped(self) -> None:
        text = "#[cfg(test)]\n#[allow(dead_code)]\nfn only_in_tests() {\n    1;\n}\nfn prod() {}\n"
        stripped, _ = rule_drift.strip_test_items(text)
        self.assertNotIn("only_in_tests", stripped)
        self.assertIn("fn prod", stripped)


class MaskSourceTests(unittest.TestCase):
    def test_braces_in_strings_comments_and_chars_are_masked(self) -> None:
        text = 'fn f() { let a = "{"; let b = \'}\'; // {\n let c = r#"}"#; /* { */ }'
        masked = rule_drift.mask_source(text)
        self.assertEqual(len(masked), len(text))
        self.assertEqual(masked.count("{"), 1)
        self.assertEqual(masked.count("}"), 1)

    def test_lifetimes_are_not_char_literals(self) -> None:
        text = "fn f<'a>(x: &'a str) -> &'a str { x }"
        masked = rule_drift.mask_source(text)
        self.assertIn("{ x }", masked)


class RuleTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)

    def tearDown(self) -> None:
        self.tmp.cleanup()

    def test_each_rule_is_counted_in_production_code(self) -> None:
        write_crate(
            self.root,
            "temps-demo",
            {
                "src/lib.rs": """\
                    use anyhow::Result;

                    #[derive(Debug, thiserror::Error)]
                    pub enum DemoError {
                        #[error("Demo {id} not found")]
                        NotFound { id: i32 },
                        #[error("Internal: {0}")]
                        Internal(String),
                        #[error("{0}")]
                        Passthrough(std::io::Error),
                    }

                    impl From<DemoError> for Problem {
                        fn from(e: DemoError) -> Self {
                            match e {
                                DemoError::NotFound { .. } => not_found(),
                                _ => internal(),
                            }
                        }
                    }
                    """,
                "src/handlers/demo.rs": """\
                    use sea_orm::EntityTrait;

                    async fn guarded(RequireAuth(auth): RequireAuth) -> Result<Json<Typed>, Problem> {
                        permission_guard!(auth, DemoRead);
                        todo_ok()
                    }

                    async fn unguarded(RequireAuth(auth): RequireAuth) -> Result<Json<serde_json::Value>, Problem> {
                        let rows = demo::Entity::find().all(db).await?;
                        Ok(Json(json!({})))
                    }
                    """,
                "src/main.rs": "fn main() -> anyhow::Result<()> { Ok(()) }\n",
                "tests/it.rs": "#[test]\n#[ignore]\nfn needs_docker() { let _ = anyhow::anyhow!(\"x\"); }\n",
            },
        )
        got = counts(self.root)["temps-demo"]
        self.assertEqual(got.get("handler_db_access"), 2)
        self.assertEqual(got.get("problem_catch_all"), 1)
        self.assertEqual(got.get("json_value_response"), 1)
        self.assertEqual(got.get("lazy_error_variants"), 2)
        self.assertEqual(got.get("unguarded_require_auth"), 1)
        # tests/ and src/main.rs do not count for anyhow; `#[ignore]` does.
        self.assertEqual(got.get("anyhow_in_library"), 1)
        self.assertEqual(got.get("ignore_without_reason"), 1)

    def test_test_code_is_not_counted(self) -> None:
        write_crate(
            self.root,
            "temps-demo",
            {
                "src/lib.rs": """\
                    pub fn prod() {}

                    #[cfg(test)]
                    mod tests;

                    #[cfg(test)]
                    mod inline {
                        use anyhow::Result;
                        #[test]
                        #[ignore = "run by the docker CI job with --ignored"]
                        fn t() {}
                    }
                    """,
                "src/tests.rs": "use anyhow::Context;\n",
            },
        )
        got = counts(self.root)["temps-demo"]
        self.assertNotIn("anyhow_in_library", got)
        self.assertEqual(got.get("ignore_with_reason"), 1)

    def test_reqwest_clients_with_their_own_tls_are_counted(self) -> None:
        write_crate(
            self.root,
            "temps-demo",
            {
                "src/lib.rs": (
                    "fn own() {\n    let _ = reqwest::Client::builder();\n    let _ = reqwest::Client::new();\n}\n"
                    "fn shared() { let _ = temps_core::http_client::client_builder(); }\n"
                    "#[cfg(test)]\nmod tests { fn t() { let _ = reqwest::Client::new(); } }\n"
                )
            },
        )
        self.assertEqual(counts(self.root)["temps-demo"].get("reqwest_client_own_tls"), 2)

    def test_reqwest_builder_and_imported_client_forms_are_counted(self) -> None:
        write_crate(
            self.root,
            "temps-demo",
            {
                "src/lib.rs": (
                    "use reqwest::{Client, StatusCode};\n"
                    "fn own() {\n    let _ = reqwest::ClientBuilder::new();\n"
                    "    let _ = Client::builder();\n    let _ = Client::new();\n}\n"
                ),
                "src/aliased.rs": (
                    "use reqwest::Client as Http;\nuse reqwest::ClientBuilder;\n"
                    "fn own() {\n    let _ = Http::new();\n    let _ = ClientBuilder::new();\n}\n"
                ),
                # Another library's `Client` is not reqwest's, even next to
                # a comment or string that mentions reqwest's.
                "src/other.rs": (
                    "use aws_sdk_s3::Client;\n// Not this: use reqwest::Client;\n"
                    'const DOC: &str = "use reqwest::ClientBuilder;";\n'
                    "fn other() {\n    let _ = Client::new();\n    let _ = ClientBuilder::new();\n}\n"
                ),
            },
        )
        self.assertEqual(counts(self.root)["temps-demo"].get("reqwest_client_own_tls"), 5)

    def test_rcgen_default_keys_are_counted_in_production_code_only(self) -> None:
        write_crate(
            self.root,
            "temps-demo",
            {
                "src/lib.rs": (
                    "use rcgen::generate_simple_self_signed;\n"
                    "// Not this: rcgen::generate_simple_self_signed(names)\n"
                    "fn own() { let _ = rcgen::generate_simple_self_signed(names); }\n"
                    "fn named() { let _ = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256); }\n"
                    "#[cfg(test)]\nmod tests { fn t() { let _ = rcgen::generate_simple_self_signed(names); } }\n"
                )
            },
        )
        self.assertEqual(counts(self.root)["temps-demo"].get("rcgen_default_key"), 2)

    def test_files_a_test_module_loads_by_path_are_test_code(self) -> None:
        call = "fn t() { let _ = rcgen::generate_simple_self_signed(names); }\n"
        write_crate(
            self.root,
            "temps-demo",
            {
                "src/lib.rs": '#[path = "wired.rs"]\nmod production;\n#[cfg(test)]\nmod tests;\n',
                "src/tests.rs": '#[cfg(unix)]\n#[path = "traffic_tests.rs"]\nmod traffic;\n',
                "src/traffic_tests.rs": (
                    '#[path = "more_tests.rs"]\n#[allow(dead_code)]\nmod more;\n'
                    '#[path = "../src/parent_tests.rs"]\nmod parent;\n'
                    '/*\n#[path = "wired.rs"]\nmod wired;\n*/\n'
                    'mod nested {\n    #[path = "nested.rs"]\n    mod helper;\n}\n'
                    "const DOC: &str = r#\"\n#[path = \"quoted.rs\"]\nmod quoted;\n\"#;\n" + call
                ),
                "src/more_tests.rs": call,
                "src/parent_tests.rs": call,
                # Loaded by production code, or only mentioned in a test file.
                # The one named in `mod nested` is another directory's.
                "src/nested.rs": call,
                "src/wired.rs": call,
                "src/quoted.rs": call,
            },
        )
        found = rule_drift.collect(self.root)["temps-demo"].findings
        self.assertEqual(
            [f.path for f in found if f.metric == "rcgen_default_key"],
            [f"crates/temps-demo/src/{name}.rs" for name in ("nested", "quoted", "wired")],
        )

    def test_anyhow_allowed_in_binary_crate(self) -> None:
        write_crate(self.root, "temps-cli", {"src/lib.rs": "use anyhow::Result;\n"})
        self.assertNotIn("anyhow_in_library", counts(self.root).get("temps-cli", {}))

    def test_long_function_and_file_are_reported(self) -> None:
        body = "\n".join("    let _ = 1;" for _ in range(rule_drift.FUNCTION_LINE_LIMIT))
        filler = "\n".join(f"const C{i}: u8 = 0;" for i in range(rule_drift.FILE_LINE_LIMIT))
        write_crate(self.root, "temps-demo", {"src/lib.rs": f"fn long() {{\n{body}\n}}\n{filler}\n"})
        got = counts(self.root)["temps-demo"]
        self.assertEqual(got.get("functions_over_300_lines"), 1)
        self.assertEqual(got.get("files_over_3000_lines"), 1)


class ProviderBoundaryTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)

    def tearDown(self) -> None:
        self.tmp.cleanup()

    def test_naming_a_provider_counts_only_outside_its_module_and_tests(self) -> None:
        write_crate(
            self.root,
            "temps-ingress",
            {
                "src/providers/cloudflare.rs": """\
                    pub const KIND: &str = "cloudflare_tunnel";
                    fn own() { crate::providers::cloudflare::KIND; }
                    """,
                # A provider's old place outside `providers/` is not its module.
                "src/cloudflare.rs": """\
                    fn stale() { crate::cloudflare::KIND; }
                    """,
                "src/providers/tailscale/mod.rs": """\
                    pub const KIND: &str = "tailscale";
                    """,
                "src/service.rs": """\
                    // A comment naming crate::tailscale::KIND is not code.
                    fn engine() {
                        let a = crate::cloudflare::KIND;
                        let b = "tailscale";
                        let c = "tailscale is a word in a sentence";
                    }

                    #[cfg(test)]
                    mod tests {
                        fn fixture() { crate::cloudflare::KIND; }
                    }
                    """,
            },
        )
        write_crate(self.root, "temps-other", {"src/lib.rs": 'fn x() { tailscale::KIND; }\n'})
        found = counts(self.root)
        self.assertEqual(found["temps-ingress"].get("provider_named_outside_module"), 3)
        self.assertNotIn("provider_named_outside_module", found.get("temps-other", {}))

    def test_settings_row_writes_outside_the_funnel_are_counted(self) -> None:
        funnel = "fn store() { settings::ActiveModel { id: Set(1) }; }\n"
        write_crate(self.root, "temps-config", {"src/lib.rs": "", "src/settings_guard.rs": funnel})
        writes = [
            "temps_entities::settings::ActiveModel { id: Set(1) };",
            "settings::Entity::update_many();",
            'db.execute("UPDATE settings SET data = $1 WHERE id = 1");',
            'db.execute(r#"update "settings" set data = $1"#);',
            'db.execute("DELETE FROM settings");',
            'db.execute("/* clean up */ DELETE FROM settings");',
            'db.execute("WITH old AS (SELECT 1)\\n    DELETE FROM settings");',
            'db.execute("SELECT 1; DELETE FROM settings");',
            'db.execute("INSERT INTO settings VALUES (1, $1, now(), now())");',
            'db.execute("INSERT INTO settings SELECT * FROM old");',
            'db.execute("INSERT INTO settings AS s (id, data) VALUES (1, $1)");',
            'db.execute("UPDATE settings AS s SET data = $1");',
            'db.execute("UPDATE ONLY public.settings s SET \\"data\\" = $1");',
            'db.execute("/* why */ UPDATE settings SET data = $1");',
            'db.execute("-- why\\nUPDATE settings SET data = $1");',
            'let (a, b) = ("/api/*", "UPDATE settings SET data = $1 /* why */");',
            'db.execute("UPDATE settings AS s SET (data, updated_at) = ($1, now())");',
            "db.execute(\"WITH m AS (SELECT '--') UPDATE settings SET data = $1\");",
            "db.execute(\"WITH m AS (SELECT '/*') UPDATE settings SET data = '*/'\");",
            'db.execute("SELECT 1 AS \\"--\\"; DELETE FROM settings");',
            "db.execute(r#\"WITH m AS (SELECT '--') UPDATE settings SET data = $1\"#);",
            'db.execute("-- why\\r UPDATE settings SET data = $1");',
            'db.execute("SELECT $$ -- $$; UPDATE settings SET data = $1");',
            "db.execute(\"SELECT E'it\\\\'s -- x'; UPDATE settings SET data = $1\");",
            # A comment counts too. What is one is not worth a parser here.
            'db.execute("SELECT 1 -- UPDATE settings SET data = 1");',
        ]
        others = [
            "project_settings::ActiveModel { id: Set(1) };",
            "settings::Entity::find_by_id(1);",
            'error!("Failed to update settings: {}", e);',
            'error!("Failed to delete from settings: {}", e);',
            'db.execute("DELETE FROM settings_history");',
            'db.execute("UPDATE settings_history SET data = $1");',
            'db.execute("INSERT INTO settings_history VALUES (1)");',
            "// UPDATE settings SET data = $1 WHERE id = 1",
            "/* DELETE FROM settings */",
            'error!("Could not update settings and set up the server");',
            'error!("Could not update settings and set (the defaults)");',
            'error!("Could not update settings values");',
        ]
        lines = [*writes, *others, 'db.execute(r#"', "    DELETE FROM settings", '"#);']
        tests = "#[cfg(test)]\nmod tests { fn g() { settings::ActiveModel::new(); } }"
        write_crate(self.root, "temps-demo", {"src/lib.rs": "\n".join([*lines, tests, ""])})
        results = rule_drift.collect(self.root)
        found = [
            lines[finding.line - 1]
            for finding in results["temps-demo"].findings
            if finding.metric == "settings_row_written_directly"
        ]
        self.assertEqual(found, [*writes, 'db.execute(r#"'])
        self.assertNotIn("settings_row_written_directly", counts(self.root).get("temps-config", {}))

    def test_blank_lines_do_not_slow_the_settings_check_down(self) -> None:
        # A stripped test module leaves thousands of them.
        started = time.perf_counter()
        self.assertIsNone(rule_drift._SETTINGS_ROW_WRITE_SQL.search("\n" * 40_000))
        self.assertLess(time.perf_counter() - started, 1)


class UnmountedHandlerTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)

    def tearDown(self) -> None:
        self.tmp.cleanup()

    def unmounted(self, files: dict[str, str]) -> list[tuple[str, int, str]]:
        write_crate(self.root, "temps-demo", files)
        return [
            (finding.path.removeprefix("crates/temps-demo/src/"), finding.line, finding.detail)
            for finding in rule_drift.collect(self.root)["temps-demo"].findings
            if finding.metric == "unmounted_handler"
        ]

    @staticmethod
    def handler(name: str) -> str:
        return f'#[utoipa::path(get, path = "/{name}")]\npub async fn {name}() {{}}\n'

    def test_a_handler_that_no_route_mounts_is_reported(self) -> None:
        source = self.handler("mounted") + self.handler("forgotten")
        # The OpenAPI list and a lookup by the same name mount nothing.
        source += "#[openapi(paths(mounted, forgotten))]\nstruct Doc;\n"
        source += "fn f() { map.get(forgotten); }\n"
        source += 'fn routes() { Router::new().route("/mounted", get(mounted)) } // .route("/x", get(forgotten))\n'
        self.assertEqual(self.unmounted({"src/lib.rs": source}), [("lib.rs", 4, "forgotten")])

    def test_every_way_to_mount_counts(self) -> None:
        names = ["bare", "chained", "layered", "qualified", "typed", "filtered", "absolute", "elsewhere"]
        routes = """\
            fn routes() -> Router {
                Router::new()
                    .route("/a", get(bare).post(chained))
                    .route(
                        "/b",
                        put(layered).layer(DefaultBodyLimit::max(limit())),
                    )
                    .route("/c", delete(handlers::qualified))
                    .route("/d", patch(typed::<State>))
                    .route("/e", on(MethodFilter::GET, filtered))
                    .route("/f", axum::routing::get(crate::handlers::absolute))
                    .fallback(any(elsewhere))
            }
            """
        self.assertEqual(
            self.unmounted({"src/handlers.rs": "".join(map(self.handler, names)), "src/lib.rs": routes}), []
        )

    def test_a_route_in_a_test_does_not_mount(self) -> None:
        source = self.handler("only_in_tests")
        source += '#[cfg(test)]\nmod tests {\n    fn app() { Router::new().route("/x", get(only_in_tests)); }\n}\n'
        self.assertEqual(self.unmounted({"src/lib.rs": source}), [("lib.rs", 2, "only_in_tests")])

    def test_a_route_counts_only_for_the_handler_it_means(self) -> None:
        # Four modules with a `list` handler: `a` mounts its own, `lib.rs`
        # mounts those of `b` and `d`, and nothing mounts the one of `c`.
        files = {f"src/{module}.rs": self.handler("list") for module in ("a", "b", "c")}
        files["src/a.rs"] += 'fn routes() { Router::new().route("/a", get(list)) }\n'
        files["src/d/mod.rs"] = self.handler("list")
        files["src/lib.rs"] = 'fn routes() { Router::new().route("/b", get(b::list)).route("/d", get(d::list)) }\n'
        self.assertEqual(self.unmounted(files), [("c.rs", 2, "list")])

    def test_same_named_modules_are_told_apart(self) -> None:
        for number, routes in enumerate(
            [
                "fn routes() { Router::new().route(\"/a\", get(crate::a::handlers::list)) }",
                "use a::handlers::list;\nfn routes() { Router::new().route(\"/a\", get(list)) }",
                "use crate::a::handlers;\nfn routes() { Router::new().route(\"/a\", get(handlers::list)) }",
                "use a::{b, handlers::{self, list as all}};\nfn routes() { Router::new().route(\"/a\", get(all)) }",
            ]
        ):
            with self.subTest(routes=routes), tempfile.TemporaryDirectory() as root:
                self.root = Path(root)
                files = {f"src/{module}/handlers.rs": self.handler("list") for module in ("a", "b")}
                files["src/lib.rs"] = routes + "\n"
                self.assertEqual(self.unmounted(files), [("b/handlers.rs", 2, "list")], number)

    def test_a_relative_path_starts_at_the_module_of_its_file(self) -> None:
        files = {f"src/{module}/handlers.rs": self.handler("list") for module in ("a", "b")}
        files["src/a/routes.rs"] = 'fn routes() { Router::new().route("/a", get(super::handlers::list)) }\n'
        self.assertEqual(self.unmounted(files), [("b/handlers.rs", 2, "list")])

    def test_a_route_through_a_glob_or_a_re_export_is_not_a_failure(self) -> None:
        files = {"src/handlers/crud.rs": self.handler("list") + self.handler("create")}
        files["src/handlers/mod.rs"] = "pub use crud::*;\n"
        files["src/lib.rs"] = (
            'use handlers::*;\nfn routes() { Router::new().route("/a", get(list).post(handlers::create)) }\n'
        )
        self.assertEqual(self.unmounted(files), [])

    def test_a_handler_mounted_without_a_method_router_in_the_route_counts(self) -> None:
        source = "".join(map(self.handler, ["direct", "by_closure", "by_value", "by_function", "forgotten"]))
        source += """
fn routes() {
    let closure = || post(by_closure);
    let value: MethodRouter<S> = get(by_value);
    Router::new()
        .route("/a", closure())
        .route("/b", value.layer(limit()))
        .route("/c", function())
        .fallback(direct)
}
fn function() -> MethodRouter<S> {
    get(by_function)
}
"""
        self.assertEqual(self.unmounted({"src/lib.rs": source}), [("lib.rs", 10, "forgotten")])

    def test_a_name_means_what_it_means_where_the_route_is(self) -> None:
        source = "".join(map(self.handler, ["one", "two", "three", "forgotten"]))
        source += """
fn first() {
    let router = get(one);
    Router::new().route("/1", router)
}
fn second() {
    let router = get(forgotten);
    let router = get(two);
    if nested() {
        let router = get(forgotten);
    }
    Router::new().route("/2", router)
}
fn third() {
    fn router() -> MethodRouter { get(three) }
    Router::new().route("/3", router())
}
"""
        self.assertEqual(self.unmounted({"src/lib.rs": source}), [("lib.rs", 8, "forgotten")])

    def test_an_import_in_one_function_says_nothing_about_another(self) -> None:
        files = {f"src/{module}.rs": self.handler("list") for module in ("a", "b", "c")}
        files["src/lib.rs"] = """
fn first() { use crate::a::list; Router::new().route("/a", get(list)) }
fn second() { use crate::b::list; Router::new().route("/b", get(list)) }
"""
        self.assertEqual(self.unmounted(files), [("c.rs", 2, "list")])

    def test_a_function_of_the_same_file_mounts_no_handler_of_another(self) -> None:
        routes = 'fn routes() { Router::new().route("/a", get(list)) }\n'
        for local, expected in [
            ("async fn list() {}\n", [("a.rs", 2, "list")]),
            # A method is not what `list` means, and these two may be `a::list`.
            ("impl Service { fn list(&self) {} }\nuse crate::a::*;\n", []),
            ("use crate::api::list;\n", []),
        ]:
            with self.subTest(local=local), tempfile.TemporaryDirectory() as root:
                self.root = Path(root)
                files = {"src/a.rs": self.handler("list"), "src/api.rs": "pub use crate::a::list;\n"}
                self.assertEqual(self.unmounted({**files, "src/lib.rs": local + routes}), expected)


class BaselineTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        (self.root / "scripts").mkdir()
        write_crate(self.root, "temps-demo", {"src/lib.rs": "use anyhow::Result;\n"})

    def tearDown(self) -> None:
        self.tmp.cleanup()

    def run_main(self, *args: str) -> int:
        return rule_drift.main(["--root", str(self.root), *args])

    def test_update_then_check_passes(self) -> None:
        self.assertEqual(self.run_main("--update-baseline"), 0)
        baseline = json.loads((self.root / "scripts/rule-baseline.json").read_text(encoding="utf-8"))
        self.assertEqual(baseline["crates"]["temps-demo"]["anyhow_in_library"], 1)
        self.assertEqual(self.run_main(), 0)

    def test_rise_above_baseline_fails(self) -> None:
        self.assertEqual(self.run_main("--update-baseline"), 0)
        (self.root / "crates/temps-demo/src/more.rs").write_text("fn f() -> anyhow::Result<()> { Ok(()) }\n")
        self.assertEqual(self.run_main(), 1)

    def test_new_crate_starts_at_zero(self) -> None:
        self.assertEqual(self.run_main("--update-baseline"), 0)
        write_crate(self.root, "temps-new", {"src/lib.rs": "#[derive(thiserror::Error)]\nenum E {\n    Other(String),\n}\n"})
        self.assertEqual(self.run_main(), 1)

    def test_drop_below_baseline_passes(self) -> None:
        self.assertEqual(self.run_main("--update-baseline"), 0)
        (self.root / "crates/temps-demo/src/lib.rs").write_text("pub fn clean() {}\n")
        self.assertEqual(self.run_main(), 0)

    def test_missing_baseline_is_an_error(self) -> None:
        self.assertEqual(self.run_main(), 2)


if __name__ == "__main__":
    unittest.main()
