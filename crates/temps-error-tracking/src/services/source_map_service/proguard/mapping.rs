// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! ProGuard and R8 mapping files: what an obfuscated class, method and line
//! of an Android or JVM build were called in the source.
//!
//! ```text
//! com.example.Checkout -> a.b:
//! # {"id":"sourceFile","fileName":"Checkout.kt"}
//!     int total -> a
//!     1:1:void <init>():10:10 -> <init>
//!     5:7:void pay(int):20:22 -> a
//!     8:8:void com.example.Card.charge():30:30 -> a
//!     8:8:void pay(int):23 -> a
//! ```
//!
//! A class line names the original and obfuscated class; the indented lines
//! under it are its fields and methods. A method line may carry the range of
//! obfuscated lines it covers and the original lines they came from. Lines
//! that share a range are one inlined call chain, innermost first.
//!
//! Only the class lines are read up front: an index from each obfuscated
//! class to its section of the text. A class's methods are parsed when a
//! frame of that class is deobfuscated, so a mapping costs its text plus a
//! small entry per class.

use std::collections::HashMap;

/// Most inlined frames one obfuscated frame expands to.
pub const MAX_INLINED_FRAMES: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
struct ClassEntry {
    original: Box<str>,
    /// Byte range of the class's member lines in the text.
    members: (usize, usize),
}

/// A parsed mapping file.
#[derive(Debug)]
pub struct ProguardMapping {
    text: String,
    classes: HashMap<Box<str>, ClassEntry>,
    /// Original class name to the source file R8 recorded for it.
    source_files: HashMap<Box<str>, Box<str>>,
}

/// One frame in the source, for an obfuscated frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OriginalFrame {
    /// The class, fully qualified.
    pub class: String,
    pub method: String,
    pub line: Option<u32>,
    /// The source file R8 recorded for the class, e.g. `Checkout.kt`.
    pub file: Option<String>,
}

/// A method line of a class section.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Member<'a> {
    range: Option<(u32, u32)>,
    /// The class a method inlined from another class belongs to.
    class: Option<&'a str>,
    name: &'a str,
    original: Option<(u32, Option<u32>)>,
    obfuscated: &'a str,
}

fn parse_member(line: &str) -> Option<Member<'_>> {
    let (left, obfuscated) = line.trim().rsplit_once(" -> ")?;
    let obfuscated = obfuscated.trim();
    // `5:7:void pay(int):20:22`: the obfuscated range, if any.
    let (range, signature) = match left.split_once(':') {
        Some((start, rest)) if start.bytes().all(|b| b.is_ascii_digit()) && !start.is_empty() => {
            let (end, signature) = rest.split_once(':')?;
            (Some((start.parse().ok()?, end.parse().ok()?)), signature)
        }
        _ => (None, left),
    };
    // A field has no parameter list.
    let open = signature.find('(')?;
    let close = open + signature[open..].find(')')?;
    let qualified = signature[..open].rsplit(' ').next()?.trim();
    if qualified.is_empty() {
        return None;
    }
    let (class, name) = match qualified.rsplit_once('.') {
        Some((class, name)) => (Some(class), name),
        None => (None, qualified),
    };
    let original = signature[close + 1..].strip_prefix(':').and_then(|lines| {
        let mut parts = lines.split(':');
        let start = parts.next()?.trim().parse().ok()?;
        let end = parts.next().and_then(|end| end.trim().parse().ok());
        Some((start, end))
    });
    Some(Member {
        range,
        class,
        name,
        original,
        obfuscated,
    })
}

/// The source file of a `# {"id":"sourceFile","fileName":"X.kt"}` line.
fn source_file(comment: &str) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Meta {
        id: String,
        #[serde(rename = "fileName")]
        file_name: Option<String>,
    }
    let meta: Meta = serde_json::from_str(comment.trim_start_matches('#').trim()).ok()?;
    (meta.id == "sourceFile")
        .then_some(meta.file_name)
        .flatten()
        .filter(|name| !name.is_empty() && name.len() <= 255)
}

impl ProguardMapping {
    /// Index `text`. `None` when it has no class line, so is not a mapping.
    pub fn parse(text: String) -> Option<Self> {
        let mut classes: HashMap<Box<str>, ClassEntry> = HashMap::new();
        let mut source_files: HashMap<Box<str>, Box<str>> = HashMap::new();
        // The class whose section is being read: its obfuscated name and
        // where its members start.
        let mut open: Option<(Box<str>, usize)> = None;
        let mut last_original: Option<Box<str>> = None;
        let mut offset = 0;
        for line in text.split_inclusive('\n') {
            let start = offset;
            offset += line.len();
            let trimmed = line.trim_end();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.starts_with(char::is_whitespace) {
                continue;
            }
            if trimmed.starts_with('#') {
                // R8 puts the source file just under its class line.
                if let (Some(original), Some(file)) = (&last_original, source_file(trimmed)) {
                    source_files.insert(original.clone(), file.into_boxed_str());
                }
                continue;
            }
            let Some((original, obfuscated)) = trimmed
                .strip_suffix(':')
                .and_then(|class| class.split_once(" -> "))
            else {
                continue;
            };
            if let Some((name, members)) = open.take() {
                if let Some(entry) = classes.get_mut(&name) {
                    entry.members = (members, start);
                }
            }
            let obfuscated: Box<str> = obfuscated.trim().into();
            let original: Box<str> = original.trim().into();
            classes.insert(
                obfuscated.clone(),
                ClassEntry {
                    original: original.clone(),
                    members: (offset, offset),
                },
            );
            last_original = Some(original);
            open = Some((obfuscated, offset));
        }
        if let Some((name, members)) = open {
            if let Some(entry) = classes.get_mut(&name) {
                entry.members = (members, text.len());
            }
        }
        if classes.is_empty() {
            return None;
        }
        Some(Self {
            text,
            classes,
            source_files,
        })
    }

    /// The mapping's text.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Bytes of text this mapping holds, for cache accounting.
    pub fn size(&self) -> usize {
        self.text.len() + self.classes.len() * 64 + self.source_files.len() * 64
    }

    pub fn class_count(&self) -> usize {
        self.classes.len()
    }

    /// The original name of an obfuscated class.
    pub fn original_class(&self, obfuscated: &str) -> Option<&str> {
        self.classes.get(obfuscated).map(|entry| &*entry.original)
    }

    fn source_file_of(&self, class: &str) -> Option<String> {
        self.source_files.get(class).map(|file| file.to_string())
    }

    fn members<'a>(&'a self, entry: &ClassEntry) -> impl Iterator<Item = Member<'a>> + 'a {
        let (start, end) = entry.members;
        self.text
            .get(start..end)
            .unwrap_or_default()
            .lines()
            .filter(|line| !line.trim_start().starts_with('#'))
            .filter_map(parse_member)
    }

    /// The frames in the source an obfuscated frame stands for, innermost
    /// first: more than one when R8 inlined calls into the method. Empty
    /// when the class or method is not in the mapping.
    pub fn deobfuscate_frame(
        &self,
        class: &str,
        method: &str,
        line: Option<u32>,
    ) -> Vec<OriginalFrame> {
        let Some(entry) = self.classes.get(class) else {
            return Vec::new();
        };
        let candidates: Vec<Member<'_>> = self
            .members(entry)
            .filter(|member| member.obfuscated == method)
            .collect();
        if candidates.is_empty() {
            return Vec::new();
        }
        let at_line: Vec<&Member<'_>> = match line {
            Some(line) => candidates
                .iter()
                .filter(|member| {
                    member
                        .range
                        .is_some_and(|(start, end)| (start..=end).contains(&line))
                })
                .collect(),
            None => Vec::new(),
        };
        let chosen: Vec<&Member<'_>> = if at_line.is_empty() {
            // No line to match: the method's name, when every candidate
            // agrees on it, without a line.
            let first = &candidates[0];
            if candidates
                .iter()
                .all(|member| member.name == first.name && member.class == first.class)
            {
                vec![first]
            } else {
                Vec::new()
            }
        } else {
            at_line
        };
        let mapped_line = |member: &Member<'_>| -> Option<u32> {
            if at_line_is_empty(line, member) {
                return None;
            }
            let line = line?;
            match (member.range, member.original) {
                (Some((start, _)), Some((original, Some(original_end))))
                    if original_end > original =>
                {
                    Some(
                        original
                            .saturating_add(line.saturating_sub(start))
                            .min(original_end),
                    )
                }
                (_, Some((original, _))) => Some(original),
                (Some(_), None) => Some(line),
                (None, None) => None,
            }
        };
        chosen
            .into_iter()
            .take(MAX_INLINED_FRAMES)
            .map(|member| {
                let class = member
                    .class
                    .map(str::to_string)
                    .unwrap_or_else(|| entry.original.to_string());
                OriginalFrame {
                    file: self.source_file_of(&class),
                    method: member.name.to_string(),
                    line: mapped_line(member),
                    class,
                }
            })
            .collect()
    }
}

/// A member chosen without a line match keeps no line: its range does not
/// cover the frame's line, so mapping it would invent one.
fn at_line_is_empty(line: Option<u32>, member: &Member<'_>) -> bool {
    match (line, member.range) {
        (Some(line), Some((start, end))) => !(start..=end).contains(&line),
        _ => false,
    }
}

/// The ProGuard UUID of a mapping file: a name-based UUID of its content,
/// as `sentry-cli upload-proguard` computes it when no UUID is given.
pub fn mapping_uuid(data: &[u8]) -> uuid::Uuid {
    let namespace = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_DNS, b"guardsquare.com");
    uuid::Uuid::new_v5(&namespace, data)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A synthetic mapping in the shape R8 writes for a Kotlin app.
    pub(crate) const MAPPING: &str = "\
# compiler: R8
# pg_map_id: 0f1e2d3
com.example.shop.CheckoutActivity -> a.a:
# {\"id\":\"sourceFile\",\"fileName\":\"CheckoutActivity.kt\"}
    android.widget.Button payButton -> a
    1:1:void <init>():12:12 -> <init>
    1:4:void onCreate(android.os.Bundle):20:23 -> onCreate
    5:5:void com.example.shop.Cart.total():41:41 -> onCreate
    5:5:void onCreate(android.os.Bundle):24 -> onCreate
    1:3:void submit():50:52 -> b
    void reset() -> c
    void reset(int) -> d
com.example.shop.Cart -> a.b:
# {\"id\":\"sourceFile\",\"fileName\":\"Cart.kt\"}
    1:2:int total():40:41 -> a
com.example.shop.PaymentFailed -> a.c:
";

    fn mapping() -> ProguardMapping {
        ProguardMapping::parse(MAPPING.to_string()).expect("a mapping")
    }

    #[test]
    fn classes_are_indexed_and_text_without_classes_is_not_a_mapping() {
        let mapping = mapping();
        assert_eq!(mapping.class_count(), 3);
        assert_eq!(
            mapping.original_class("a.a"),
            Some("com.example.shop.CheckoutActivity")
        );
        assert_eq!(
            mapping.original_class("a.c"),
            Some("com.example.shop.PaymentFailed")
        );
        assert_eq!(mapping.original_class("z.z"), None);
        assert!(ProguardMapping::parse("not a mapping\n{}".into()).is_none());
        assert!(ProguardMapping::parse(String::new()).is_none());
    }

    #[test]
    fn a_line_in_a_range_maps_to_its_original_line() {
        let frames = mapping().deobfuscate_frame("a.a", "onCreate", Some(3));
        assert_eq!(
            frames,
            vec![OriginalFrame {
                class: "com.example.shop.CheckoutActivity".into(),
                method: "onCreate".into(),
                line: Some(22),
                file: Some("CheckoutActivity.kt".into()),
            }]
        );
        let frames = mapping().deobfuscate_frame("a.a", "b", Some(2));
        assert_eq!(frames[0].method, "submit");
        assert_eq!(frames[0].line, Some(51));
    }

    #[test]
    fn an_inlined_call_expands_innermost_first() {
        let frames = mapping().deobfuscate_frame("a.a", "onCreate", Some(5));
        assert_eq!(frames.len(), 2, "{frames:?}");
        assert_eq!(frames[0].class, "com.example.shop.Cart");
        assert_eq!(frames[0].method, "total");
        assert_eq!(frames[0].line, Some(41));
        assert_eq!(frames[0].file.as_deref(), Some("Cart.kt"));
        assert_eq!(frames[1].method, "onCreate");
        assert_eq!(frames[1].line, Some(24));
    }

    #[test]
    fn a_method_without_lines_maps_by_name_and_an_ambiguous_one_does_not() {
        let frames = mapping().deobfuscate_frame("a.a", "c", None);
        assert_eq!(frames[0].method, "reset");
        assert_eq!(frames[0].line, None);
        // A line outside every range: the name, without inventing a line.
        let frames = mapping().deobfuscate_frame("a.b", "a", Some(99));
        assert_eq!(frames[0].method, "total");
        assert_eq!(frames[0].line, None);
        assert!(mapping().deobfuscate_frame("a.a", "zz", Some(1)).is_empty());
        // Two methods share the name and no range covers the line.
        assert!(mapping()
            .deobfuscate_frame("a.a", "onCreate", Some(99))
            .is_empty());
        assert!(mapping().deobfuscate_frame("q.q", "a", Some(1)).is_empty());
    }

    #[test]
    fn member_lines_parse_with_and_without_ranges() {
        let member = parse_member("    5:7:void pay(int):20:22 -> a").expect("method");
        assert_eq!(member.range, Some((5, 7)));
        assert_eq!(member.name, "pay");
        assert_eq!(member.original, Some((20, Some(22))));
        let member = parse_member("    void a.b.C.run() -> b").expect("method");
        assert_eq!(member.class, Some("a.b.C"));
        assert_eq!(member.range, None);
        assert!(parse_member("    int total -> a").is_none(), "a field");
        assert!(parse_member("garbage").is_none());
    }

    #[test]
    fn the_uuid_is_derived_from_the_content() {
        let a = mapping_uuid(MAPPING.as_bytes());
        assert_eq!(a, mapping_uuid(MAPPING.as_bytes()));
        assert_ne!(a, mapping_uuid(b"other"));
        assert_eq!(a.get_version_num(), 5);
    }
}
