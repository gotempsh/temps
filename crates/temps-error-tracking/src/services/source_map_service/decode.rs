// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Decode an uploaded source map of any of the shapes bundlers emit: a
//! regular map, an index (sectioned) map, or a Metro/Hermes map as React
//! Native produces. An index map is flattened into one regular map and a
//! Hermes map is used through its regular mappings, so every lookup works on
//! the same type.

use sourcemap::{DecodedMap, SourceMap};
use thiserror::Error;

/// Why a source map cannot be used. Shown on the frames it was meant for.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SourceMapDecodeError {
    /// Not a source map at all, or broken JSON or mappings.
    #[error("not a valid source map: {detail}")]
    Malformed { detail: String },
    /// An index map section points to another map by URL instead of
    /// carrying it inline; Temps does not fetch maps.
    #[error(
        "index source map section {section} refers to an external map ({url}); \
         upload an index map with every section's map inline, or the flattened map"
    )]
    ExternalSection { section: usize, url: String },
    /// The sections of an index map could not be merged into one map.
    #[error("index source map could not be flattened: {detail}")]
    Flatten { detail: String },
}

impl SourceMapDecodeError {
    /// A stable code for the reason, for clients to match on.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Malformed { .. } => "malformed_source_map",
            Self::ExternalSection { .. } => "index_map_external_section",
            Self::Flatten { .. } => "index_map_flatten_failed",
        }
    }
}

/// Decode `bytes` as a regular, index or Hermes source map.
pub fn decode_source_map(bytes: &[u8]) -> Result<SourceMap, SourceMapDecodeError> {
    let decoded =
        sourcemap::decode_slice(bytes).map_err(|error| SourceMapDecodeError::Malformed {
            detail: error.to_string(),
        })?;
    match decoded {
        DecodedMap::Regular(map) => Ok(map),
        DecodedMap::Hermes(map) => Ok((*map).clone()),
        DecodedMap::Index(index) => {
            if let Some((section, url)) = index
                .sections()
                .enumerate()
                .find(|(_, section)| section.get_sourcemap().is_none())
                .map(|(i, section)| (i, section.get_url().unwrap_or("no url").to_string()))
            {
                return Err(SourceMapDecodeError::ExternalSection { section, url });
            }
            index
                .flatten()
                .map_err(|error| SourceMapDecodeError::Flatten {
                    detail: error.to_string(),
                })
        }
    }
}

/// The token a generated position maps to, only when it is on that line.
/// `lookup_token` falls back to the nearest token before the position, so a
/// frame past the end of the map would otherwise take the map's last token
/// and be "symbolicated" to an unrelated source line.
pub fn token_on_line(map: &SourceMap, line: u32, column: u32) -> Option<sourcemap::Token<'_>> {
    map.lookup_token(line, column)
        .filter(|token| token.get_dst_line() == line)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `function add(a,b){return a+b}` in `src/math.ts`, minified onto
    /// line 1 of `bundle.js`.
    const REGULAR: &str = r#"{"version":3,"file":"bundle.js","sources":["src/math.ts"],"sourcesContent":["export function add(a: number, b: number) {\n  return a + b;\n}\n"],"names":["add"],"mappings":"AAAO,SAASA"}"#;

    fn regular_lookup(map: &SourceMap) -> (String, u32, Option<String>) {
        let token = map
            .lookup_token(0, 9)
            .expect("a token at the function name");
        (
            token.get_source().unwrap_or_default().to_string(),
            token.get_src_line(),
            token.get_name().map(str::to_string),
        )
    }

    #[test]
    fn a_regular_map_decodes() {
        let map = decode_source_map(REGULAR.as_bytes()).expect("regular map");
        assert_eq!(
            regular_lookup(&map),
            ("src/math.ts".to_string(), 0, Some("add".to_string()))
        );
    }

    #[test]
    fn an_index_map_is_flattened_with_its_section_offsets() {
        // Two sections: the same module at line 0 and again at line 10.
        let index = format!(
            r#"{{"version":3,"file":"bundle.js","sections":[
                {{"offset":{{"line":0,"column":0}},"map":{REGULAR}}},
                {{"offset":{{"line":10,"column":0}},"map":{{"version":3,"sources":["src/cart.ts"],"names":["total"],"mappings":"AAAA,SAASA"}}}}
            ]}}"#
        );
        assert!(
            sourcemap::SourceMap::from_slice(index.as_bytes()).is_err(),
            "the regular decoder refuses an index map"
        );
        let map = decode_source_map(index.as_bytes()).expect("index map");
        assert_eq!(regular_lookup(&map).0, "src/math.ts");
        let second = map
            .lookup_token(10, 9)
            .expect("a token in the second section");
        assert_eq!(second.get_source(), Some("src/cart.ts"));
        assert_eq!(second.get_name(), Some("total"));
    }

    #[test]
    fn a_frame_past_the_maps_lines_maps_to_nothing() {
        let map = decode_source_map(REGULAR.as_bytes()).expect("regular map");
        assert!(
            map.lookup_token(40, 2).is_some(),
            "the plain lookup falls back to the last token"
        );
        assert!(token_on_line(&map, 40, 2).is_none());
        let token = token_on_line(&map, 0, 9).expect("a token on line 1");
        assert_eq!(token.get_name(), Some("add"));
    }

    #[test]
    fn a_hermes_map_decodes_through_its_regular_mappings() {
        // Metro adds `x_facebook_sources` with per-source function maps.
        let hermes = r#"{"version":3,"file":"index.android.bundle","sources":["App.tsx"],"names":["render"],"mappings":"AAAA,SAASA","x_facebook_sources":[[{"names":["<global>","render"],"mappings":"AAA,SCC"}]]}"#;
        let map = decode_source_map(hermes.as_bytes()).expect("hermes map");
        let token = map.lookup_token(0, 9).expect("a token");
        assert_eq!(token.get_source(), Some("App.tsx"));
        assert_eq!(token.get_name(), Some("render"));
    }

    #[test]
    fn unusable_maps_say_why() {
        let external =
            r#"{"version":3,"sections":[{"offset":{"line":0,"column":0},"url":"chunk-1.js.map"}]}"#;
        let error = decode_source_map(external.as_bytes()).expect_err("external section");
        assert_eq!(
            error,
            SourceMapDecodeError::ExternalSection {
                section: 0,
                url: "chunk-1.js.map".into()
            }
        );
        assert_eq!(error.code(), "index_map_external_section");

        let broken = decode_source_map(b"{\"version\":3,\"mappings\":").expect_err("broken");
        assert_eq!(broken.code(), "malformed_source_map");
    }

    fn stored_event(abs_path: &str, lineno: u64, colno: u64) -> serde_json::Value {
        serde_json::json!({
            "source": "sentry",
            "sentry": {
                "release": "r1",
                "exception": {"values": [{
                    "type": "TypeError",
                    "value": "total is undefined",
                    "stacktrace": {"frames": [{
                        "filename": "bundle.js",
                        "abs_path": abs_path,
                        "function": "a",
                        "lineno": lineno,
                        "colno": colno,
                        "in_app": true
                    }]}
                }]}
            }
        })
    }

    fn first_frame(data: &serde_json::Value) -> &serde_json::Value {
        &data["sentry"]["exception"]["values"][0]["stacktrace"]["frames"][0]
    }

    /// An index map and a Hermes map uploaded for a release symbolicate
    /// stored events; a map that cannot be used leaves the reason on the
    /// frame.
    #[tokio::test]
    #[serial_test::serial]
    async fn stored_events_use_index_and_hermes_maps_and_report_unusable_ones() {
        use sea_orm::{ActiveModelTrait, Set};
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let project_id =
            super::super::super::group_workflow::tests::create_project(db.as_ref()).await;
        let service = super::super::SourceMapService::new(db.clone());

        let index = format!(
            r#"{{"version":3,"file":"bundle.js","sections":[
                {{"offset":{{"line":0,"column":0}},"map":{REGULAR}}},
                {{"offset":{{"line":10,"column":0}},"map":{{"version":3,"sources":["src/cart.ts"],"names":["total"],"mappings":"AAAA,SAASA"}}}}
            ]}}"#
        );
        service
            .upload(
                project_id,
                "r1",
                "~/static/bundle.js",
                index.into_bytes(),
                None,
            )
            .await
            .expect("an index map is accepted");
        let mut data = stored_event("app:///static/bundle.js", 11, 9);
        service
            .symbolicate_stored_event(project_id, &mut data)
            .await;
        let frame = first_frame(&data);
        assert_eq!(frame["symbolicated"].as_bool(), Some(true), "{frame}");
        assert_eq!(frame["filename"].as_str(), Some("src/cart.ts"), "{frame}");

        let hermes = r#"{"version":3,"file":"index.android.bundle","sources":["App.tsx"],"names":["render"],"mappings":"AAAA,SAASA","x_facebook_sources":[[{"names":["<global>","render"],"mappings":"AAA,SCC"}]]}"#;
        service
            .upload(
                project_id,
                "r1",
                "~/index.android.bundle",
                hermes.as_bytes().to_vec(),
                None,
            )
            .await
            .expect("a Hermes map is accepted");
        let mut data = stored_event("app:///index.android.bundle", 1, 9);
        service
            .symbolicate_stored_event(project_id, &mut data)
            .await;
        let frame = first_frame(&data);
        assert_eq!(frame["filename"].as_str(), Some("App.tsx"), "{frame}");

        // An index map whose section is only a URL is refused on upload,
        // and one stored before that check is reported on the frame.
        let external =
            r#"{"version":3,"sections":[{"offset":{"line":0,"column":0},"url":"chunk-1.js.map"}]}"#;
        let refused = service
            .upload(
                project_id,
                "r1",
                "~/static/chunk.js",
                external.as_bytes().to_vec(),
                None,
            )
            .await
            .expect_err("external sections are refused");
        assert!(refused.to_string().contains("chunk-1.js.map"), "{refused}");
        temps_entities::source_maps::ActiveModel {
            project_id: Set(project_id),
            release: Set("r1".into()),
            file_path: Set("~/static/chunk.js".into()),
            source_map_data: Set(external.as_bytes().to_vec()),
            size_bytes: Set(external.len() as i64),
            created_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("store a legacy map");
        // Written behind the service's back, as a map stored by an older
        // release would have been before this process listed the release.
        service.release_index.forget(project_id, "r1").await;
        let mut data = stored_event("app:///static/chunk.js", 1, 0);
        service
            .symbolicate_stored_event(project_id, &mut data)
            .await;
        let frame = first_frame(&data);
        assert!(frame.get("symbolicated").is_none(), "{frame}");
        assert_eq!(
            frame["symbolication_error"]["reason"].as_str(),
            Some("index_map_external_section"),
            "{frame}"
        );
        assert_eq!(
            frame["symbolication_error"]["source_map"].as_str(),
            Some("~/static/chunk.js")
        );
    }
}
