// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A plugin that runs as a Temps service: one JSON route and one page.
//!
//! `temps plugin init --rust` writes this file as the new project's
//! `src/main.rs`, with the two constants below set to the project's name, so
//! it is compiled here with the SDK it has to keep working against.

use temps_plugin_sdk::prelude::*;
// Named by the path every SDK release has it under: the prelude of the first
// release that runs a plugin as a service may not carry it.
use temps_plugin_sdk::manifest::UiRoute;

/// The name Temps knows this plugin by. Keep it equal to `name` under
/// `[package.metadata.temps]` in `Cargo.toml`.
const NAME: &str = "my-plugin";
/// What the sidebar and the page call it.
const TITLE: &str = "My plugin";

#[derive(Default)]
struct Plugin;

impl ExternalPlugin for Plugin {
    fn manifest(&self) -> PluginManifest {
        PluginManifest::builder(NAME, env!("CARGO_PKG_VERSION"))
            .display_name(TITLE)
            .description(env!("CARGO_PKG_DESCRIPTION"))
            // The plugin keeps its own files in its data directory and asks
            // Temps for everything else through `ctx.temps()`.
            .requires_db(false)
            .nav(NavEntry {
                label: TITLE.into(),
                icon: "puzzle".into(),
                section: NavSection::Platform,
                path: format!("/{NAME}"),
                order: 50,
            })
            // The page below, which the routes of this plugin serve.
            .ui(UiManifest {
                entry_js: "/ui/app.js".into(),
                css: Vec::new(),
                routes: vec![UiRoute {
                    path: "/ui/".into(),
                    title: TITLE.into(),
                }],
            })
            .build()
    }

    fn router(&self, _ctx: PluginContext) -> axum::Router {
        axum::Router::new()
            .route("/", axum::routing::get(hello))
            .route("/ui/", axum::routing::get(page))
            .route("/ui/app.js", axum::routing::get(script))
    }
}

/// What the plugin's root answers.
#[derive(serde::Serialize)]
struct Greeting {
    message: String,
}

/// The plugin's API, served by Temps under `/api/x/<name>/`.
async fn hello() -> axum::Json<Greeting> {
    axum::Json(Greeting {
        message: format!("Hello from {TITLE}"),
    })
}

/// The page Temps shows for the plugin's sidebar entry.
async fn page() -> axum::response::Html<String> {
    axum::response::Html(PAGE.replace("{title}", &escape_html(TITLE)))
}

async fn script() -> impl axum::response::IntoResponse {
    (
        [(
            axum::http::header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )],
        SCRIPT,
    )
}

fn escape_html(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            other => escaped.push(other),
        }
    }
    escaped
}

/// Asks the plugin's own API, one level above the page.
const SCRIPT: &str = "fetch(new URL('../', location.href).pathname.slice(0, -1)).then(r => { if (!r.ok) throw new Error('Unavailable'); return r.json(); }).then(data => { document.querySelector('[data-message]').textContent = data.message; }).catch(() => { document.querySelector('[data-message]').textContent = 'The JSON endpoint is unavailable.'; });";

const PAGE: &str = r#"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>{title} · Temps</title>
  <style>
    :root { color-scheme: light dark; --ink:#18181b; --muted:#71717a; --paper:#fafafa; --surface:#fff; --line:#e4e4e7; }
    @media (prefers-color-scheme: dark) { :root { --ink:#f4f4f5; --muted:#a1a1aa; --paper:#09090b; --surface:#18181b; --line:#3f3f46; } }
    * { box-sizing: border-box; }
    body { margin:0; background:var(--paper); color:var(--ink); font:14px ui-sans-serif,system-ui,-apple-system,BlinkMacSystemFont,"Segoe UI",sans-serif; }
    main { max-width:800px; margin:auto; padding:40px 24px; }
    h1 { margin:8px 0; font-size:30px; letter-spacing:-.03em; }
    p { color:var(--muted); line-height:1.6; }
    .card { margin-top:28px; padding:24px; border:1px solid var(--line); border-radius:12px; background:var(--surface); }
  </style>
</head>
<body>
  <main>
    <p>Temps / Plugin workspace</p>
    <h1>{title}</h1>
    <p>Your plugin is installed and ready. This page is served inside Temps.</p>
    <section class="card"><h2>Make this space yours</h2><p>Edit src/main.rs to build your interface. The plugin root still returns JSON.</p><p data-message>Checking API…</p></section>
  </main>
  <script src="./app.js" defer></script>
</body>
</html>
"#;

temps_plugin_sdk::main!(Plugin);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_manifest_names_the_plugin_and_its_sidebar_entry() {
        let manifest = Plugin.manifest();
        assert_eq!(manifest.name, NAME);
        assert_eq!(manifest.version, env!("CARGO_PKG_VERSION"));
        assert!(!manifest.requires_db);
        assert_eq!(manifest.nav.len(), 1);
        assert_eq!(manifest.nav[0].path, format!("/{NAME}"));
        // The page is declared, so Temps is told the plugin has one.
        let ui = manifest.ui.expect("the manifest declares the page");
        assert_eq!(ui.entry_js, "/ui/app.js");
        assert_eq!(ui.routes[0].path, "/ui/");
    }

    #[test]
    fn a_title_cannot_add_markup_to_the_page() {
        assert_eq!(
            escape_html("<script>alert(\"x\")</script> & 'more'"),
            "&lt;script&gt;alert(&quot;x&quot;)&lt;/script&gt; &amp; &#39;more&#39;"
        );
    }

    #[tokio::test]
    async fn the_page_names_the_plugin_and_loads_its_script() {
        let html = page().await.0;
        assert!(html.contains(&format!("<h1>{TITLE}</h1>")));
        assert!(html.contains("<script src=\"./app.js\" defer></script>"));
        assert!(!html.contains("{title}"));
    }

    #[tokio::test]
    async fn the_root_answers_json() {
        let body = serde_json::to_value(hello().await.0).unwrap();
        assert_eq!(
            body,
            serde_json::json!({ "message": format!("Hello from {TITLE}") })
        );
    }
}
