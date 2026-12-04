use super::*;
use chrono::DateTime;

fn path(s: &str) -> Scope {
    Scope::Path(ScopePath::new(s).unwrap())
}

// --- MemoryName ---

#[test]
fn memory_name_valid() {
    let name = MemoryName::new("my-memory").unwrap();
    assert_eq!(name.as_str(), "my-memory");
    assert_eq!(name.into_inner(), "my-memory");
}

#[test]
fn memory_name_empty_rejected() {
    assert!(MemoryName::new("").is_err());
}

#[test]
fn memory_name_traversal_rejected() {
    assert!(MemoryName::new("..").is_err());
    assert!(MemoryName::new("../etc/passwd").is_err());
    assert!(MemoryName::new(".hidden").is_err());
}

#[test]
fn memory_name_invalid_chars_rejected() {
    assert!(MemoryName::new("has spaces").is_err());
    assert!(MemoryName::new("has@symbol").is_err());
}

#[test]
fn memory_name_nested_valid() {
    let name = MemoryName::new("sub/path").unwrap();
    assert_eq!(name.as_str(), "sub/path");
}

#[test]
fn memory_name_display() {
    let name = MemoryName::new("test-display").unwrap();
    assert_eq!(format!("{name}"), "test-display");
}

#[test]
fn memory_name_serde_round_trip() {
    let valid: MemoryName = serde_json::from_str("\"my-memory\"").unwrap();
    assert_eq!(valid.as_str(), "my-memory");

    let invalid: Result<MemoryName, _> = serde_json::from_str("\"../etc\"");
    assert!(invalid.is_err());

    let empty: Result<MemoryName, _> = serde_json::from_str("\"\"");
    assert!(empty.is_err());
}

// --- validate_name ---

#[test]
fn validate_name_accepts_valid() {
    assert!(MemoryName::validate("my-memory").is_ok());
    assert!(MemoryName::validate("some_memory").is_ok());
    assert!(MemoryName::validate("nested/path").is_ok());
    assert!(MemoryName::validate("v1.2.3").is_ok());
}

#[test]
fn validate_name_rejects_traversal() {
    assert!(MemoryName::validate("../../etc/passwd").is_err());
    assert!(MemoryName::validate("..").is_err());
    assert!(MemoryName::validate(".hidden").is_err());
    assert!(MemoryName::validate("a/../b").is_err());
}

#[test]
fn validate_name_rejects_empty() {
    assert!(MemoryName::validate("").is_err());
}

#[test]
fn validate_name_rejects_special_chars() {
    assert!(MemoryName::validate("foo;bar").is_err());
    assert!(MemoryName::validate("foo bar").is_err());
    assert!(MemoryName::validate("foo\0bar").is_err());
}

#[test]
fn validate_name_rejects_empty_component() {
    assert!(MemoryName::validate("foo//bar").is_err());
    assert!(MemoryName::validate("/absolute").is_err());
}

// The depth limit is three components. These two pin the boundary from both
// sides: `> 3` loosened to `> 4` accepts "a/b/c/d", tightened to `> 2` (or
// `>= 3`) rejects "a/b/c".

#[test]
fn memory_name_depth_three_accepted() {
    let name = MemoryName::new("a/b/c").unwrap();
    assert_eq!(name.as_str(), "a/b/c");
}

#[test]
fn memory_name_depth_four_rejected() {
    assert!(matches!(
        MemoryName::new("a/b/c/d"),
        Err(MemoryError::InvalidInput { .. })
    ));
}

// --- Memory round-trip ---

fn make_memory() -> Memory {
    let meta = MemoryMetadata {
        tags: vec!["test".to_string(), "round-trip".to_string()],
        scope: path("my-project"),
        created_at: DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
        updated_at: DateTime::from_timestamp(1_700_000_100, 0).unwrap(),
        source: Some("unit-test".to_string()),
    };
    Memory {
        id: "550e8400-e29b-41d4-a716-446655440000".to_string(),
        name: MemoryName::new("test-memory").unwrap(),
        content: "# Hello\n\nThis is a test memory.".to_string(),
        metadata: meta,
    }
}

#[test]
fn round_trip_markdown() {
    let original = make_memory();
    let rendered = original.to_markdown().expect("to_markdown should not fail");
    let parsed = Memory::from_markdown(&rendered).expect("from_markdown should not fail");

    assert_eq!(original.id, parsed.id);
    assert_eq!(original.name, parsed.name);
    assert_eq!(original.content, parsed.content);
    assert_eq!(original.metadata.tags, parsed.metadata.tags);
    assert_eq!(original.metadata.scope, parsed.metadata.scope);
    assert_eq!(
        original.metadata.created_at.timestamp(),
        parsed.metadata.created_at.timestamp()
    );
    assert_eq!(
        original.metadata.updated_at.timestamp(),
        parsed.metadata.updated_at.timestamp()
    );
    assert_eq!(original.metadata.source, parsed.metadata.source);
}

#[test]
fn round_trip_global_scope() {
    let meta = MemoryMetadata::new(Scope::Root, vec!["global-tag".to_string()], None);
    let mem = Memory::new("global-mem", "Some content.", meta).unwrap();
    let rendered = mem.to_markdown().unwrap();
    let parsed = Memory::from_markdown(&rendered).unwrap();

    assert_eq!(parsed.metadata.scope, Scope::Root);
    assert_eq!(parsed.metadata.source, None);
    assert_eq!(parsed.content, "Some content.");
}

#[test]
fn round_trip_no_source() {
    let meta = MemoryMetadata::new(path("proj"), vec![], None);
    let mem = Memory::new("no-src", "Body.", meta).unwrap();
    let md = mem.to_markdown().unwrap();
    assert!(!md.contains("source:"));
    let parsed = Memory::from_markdown(&md).unwrap();
    assert_eq!(parsed.metadata.source, None);
}

// Regression for #277: from_markdown used to trim every leading '\n' after
// the closing delimiter, so this content came back as "leading".
#[test]
fn round_trip_content_with_leading_newlines() {
    let original = Memory {
        content: "\n\nleading".to_string(),
        ..make_memory()
    };
    let parsed = Memory::from_markdown(&original.to_markdown().unwrap()).unwrap();
    assert_eq!(parsed.content, "\n\nleading");
}

mod properties {
    use super::*;
    use proptest::prelude::*;

    /// Content assembled from pieces chosen to sit on the parser's seams:
    /// leading newlines next to the separator, and `---` lines that could be
    /// mistaken for a frontmatter delimiter. `.` excludes '\n', so the
    /// newlines come only from the explicit pieces.
    fn content_strategy() -> impl Strategy<Value = String> {
        let piece = prop_oneof![
            Just("\n".to_string()),
            Just("---".to_string()),
            Just("\n---\n".to_string()),
            Just("---\n".to_string()),
            ".{0,8}",
        ];
        proptest::collection::vec(piece, 0..12).prop_map(|pieces| pieces.concat())
    }

    proptest! {
        /// to_markdown then from_markdown returns the content byte for byte,
        /// with name, scope and tags intact. Fails if the body parse trims
        /// more than the one separator newline, or if a `---` line in the
        /// body is taken for the closing delimiter.
        #[test]
        fn markdown_round_trip_preserves_content(content in content_strategy()) {
            let original = Memory {
                content,
                ..make_memory()
            };
            let rendered = original.to_markdown().expect("to_markdown");
            let parsed = Memory::from_markdown(&rendered).expect("from_markdown");
            prop_assert_eq!(&parsed.content, &original.content);
            prop_assert_eq!(&parsed.name, &original.name);
            prop_assert_eq!(&parsed.metadata.scope, &original.metadata.scope);
            prop_assert_eq!(&parsed.metadata.tags, &original.metadata.tags);
        }
    }

    /// Independent oracle for memory-name validity, written from the rules
    /// rather than from `MemoryName::validate`: 1–3 `/`-separated
    /// components, each non-empty, not starting with `.`, and made only of
    /// `char::is_alphanumeric` characters or `-`, `_`, `.`.
    ///
    /// The character rule is Unicode-wide because the validator is today
    /// (`is_alphanumeric`, not `is_ascii_alphanumeric`). This pins current
    /// behaviour pending Lina's word on whether non-ASCII names are
    /// intended; a switch either way fails `name_validation_matches_oracle`
    /// and this oracle should then be changed on purpose.
    fn oracle(s: &str) -> bool {
        let components: Vec<&str> = s.split('/').collect();
        (1..=3).contains(&components.len())
            && components.iter().all(|c| {
                !c.is_empty()
                    && !c.starts_with('.')
                    && c.chars()
                        .all(|ch| ch.is_alphanumeric() || matches!(ch, '-' | '_' | '.'))
            })
    }

    /// Characters a valid component may contain, including non-ASCII
    /// alphanumerics (`é`, full-width digit one) so the Unicode-wide rule
    /// is exercised, not just ASCII.
    fn name_char() -> impl Strategy<Value = char> {
        prop_oneof![
            6 => proptest::char::range('a', 'z'),
            2 => proptest::char::range('A', 'Z'),
            2 => proptest::char::range('0', '9'),
            1 => Just('\u{e9}'),
            1 => Just('\u{ff11}'),
            1 => Just('-'),
            1 => Just('_'),
            1 => Just('.'),
        ]
    }

    /// A component valid by construction: first char never `.`.
    fn valid_component() -> impl Strategy<Value = String> {
        (
            name_char().prop_filter("no leading dot", |c| *c != '.'),
            proptest::collection::vec(name_char(), 0..8),
        )
            .prop_map(|(first, rest)| std::iter::once(first).chain(rest).collect())
    }

    /// A component that is usually valid but sometimes carries one of the
    /// defects the validator must catch: empty (so `a//b` once joined),
    /// `..`, a leading `.`, or one disallowed character inserted at a random
    /// position. An inserted `/` may instead split it into two valid
    /// components; the oracle decides.
    fn near_valid_component() -> impl Strategy<Value = String> {
        let bad_char = prop_oneof![
            Just('\0'),
            Just(' '),
            Just('\n'),
            Just('/'),
            Just('\\'),
            Just(':'),
            Just('@'),
            Just(';'),
            Just('\u{2014}'),
            Just('\u{200b}'),
            Just('\u{1f600}'),
        ];
        prop_oneof![
            24 => valid_component(),
            1 => Just(String::new()),
            1 => Just("..".to_string()),
            1 => valid_component().prop_map(|c| format!(".{c}")),
            2 => (valid_component(), bad_char, any::<prop::sample::Index>()).prop_map(
                |(c, bad, at)| {
                    let mut chars: Vec<char> = c.chars().collect();
                    chars.insert(at.index(chars.len() + 1), bad);
                    chars.into_iter().collect()
                }
            ),
        ]
    }

    /// Names near the validity boundary: 1–5 components, so both sides of
    /// the depth limit of 3 come up, occasionally with a leading or
    /// trailing `/`.
    fn near_valid_name() -> impl Strategy<Value = String> {
        (
            proptest::collection::vec(near_valid_component(), 1..=5),
            proptest::bool::weighted(0.05),
            proptest::bool::weighted(0.05),
        )
            .prop_map(|(components, leading, trailing)| {
                let mut joined = components.join("/");
                if leading {
                    joined.insert(0, '/');
                }
                if trailing {
                    joined.push('/');
                }
                joined
            })
    }

    /// Fixed inputs on each rule's edge, so every run hits them rather
    /// than relying on the random arms to reach them.
    const NAME_EDGES: &[&str] = &[
        "",
        "/",
        "//",
        "a/",
        "/a",
        "a//b",
        ".",
        "..",
        ".a",
        "a/.b",
        "a/../b",
        "a..b",
        "a.",
        "\u{e9}",
        "\u{ff11}",
        "a b",
        "a\0b",
        "a/b/c",
        "a/b/c/",
        "a/b/c/d",
        "a/b/c/d/e",
    ];

    /// Boundary-heavy names mixed with fixed edges and arbitrary strings,
    /// so both the accept and reject sides are hit routinely.
    fn name_candidate() -> impl Strategy<Value = String> {
        prop_oneof![
            6 => near_valid_name(),
            1 => proptest::sample::select(NAME_EDGES).prop_map(String::from),
            2 => any::<String>(),
        ]
    }

    /// Names valid by construction: 1–3 valid components.
    fn valid_name() -> impl Strategy<Value = String> {
        proptest::collection::vec(valid_component(), 1..=3).prop_map(|c| c.join("/"))
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(1024))]

        /// `MemoryName::new` and `FromStr` accept exactly the oracle's
        /// language. Red if any check in `MemoryName::validate` is dropped
        /// (empty component, dot prefix), loosened or tightened (depth
        /// `> 3`), or the character rule changes between Unicode-wide and
        /// ASCII-only.
        #[test]
        fn name_validation_matches_oracle(s in name_candidate()) {
            prop_assert_eq!(MemoryName::new(s.as_str()).is_ok(), oracle(&s), "input: {:?}", s);
            prop_assert_eq!(s.parse::<MemoryName>().is_ok(), oracle(&s), "input: {:?}", s);
        }

        /// A valid name displays byte-identically and re-parses, through
        /// `FromStr` and through serde, to an equal `MemoryName`.
        #[test]
        fn name_display_from_str_round_trips(s in valid_name()) {
            prop_assert!(oracle(&s), "generator produced an invalid name: {:?}", s);
            let name = MemoryName::new(s.as_str()).expect("valid by construction");
            prop_assert_eq!(name.to_string(), s.as_str());
            prop_assert_eq!(name.as_str(), s.as_str());
            let reparsed: MemoryName = name.to_string().parse().expect("displayed name parses");
            prop_assert_eq!(&reparsed, &name);
            let json = serde_json::to_string(&name).expect("serialize");
            let deserialized: MemoryName = serde_json::from_str(&json).expect("deserialize");
            prop_assert_eq!(&deserialized, &name);
        }

        /// Display ∘ parse is the identity on accepted input bytes: the
        /// validator does not normalise what it accepts.
        #[test]
        fn accepted_names_display_byte_identically(s in name_candidate()) {
            if let Ok(name) = MemoryName::new(s.as_str()) {
                prop_assert_eq!(name.to_string(), s.as_str());
                let reparsed: MemoryName = s.parse().expect("accepted name re-parses");
                prop_assert_eq!(reparsed, name);
            }
        }
    }

    /// Scope paths valid by construction: 1–3 components under the same
    /// character and leading-dot rules as names.
    fn scope_path() -> impl Strategy<Value = String> {
        proptest::collection::vec(valid_component(), 1..=3).prop_map(|c| c.join("/"))
    }

    fn valid_ref() -> impl Strategy<Value = MemoryRef> {
        let scope = prop_oneof![
            1 => Just(Scope::Root),
            3 => scope_path().prop_map(|p| path(&p)),
        ];
        (scope, valid_name()).prop_map(|(scope, n)| {
            MemoryRef::new(scope, MemoryName::new(n).expect("valid by construction"))
        })
    }

    /// Refs whose on-disk path is unambiguous: global, or a one-segment
    /// project scope.
    fn legacy_safe_ref() -> impl Strategy<Value = MemoryRef> {
        let scope = prop_oneof![
            1 => Just(Scope::Root),
            3 => valid_component().prop_map(|p| path(&p)),
        ];
        (scope, valid_name()).prop_map(|(scope, n)| {
            MemoryRef::new(scope, MemoryName::new(n).expect("valid by construction"))
        })
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(1024))]

        /// Red if the parser splits at a `;name=` other than the separator
        /// `qualified_path` writes, or slices the name at the wrong offset.
        #[test]
        fn qualified_path_round_trips(r in valid_ref()) {
            let parsed = parse_qualified_name(&r.qualified_path()).expect("own key parses");
            prop_assert_eq!(parsed, r);
        }

        /// Keys written before the `v1:` prefix still resolve to the same ref.
        #[test]
        fn unversioned_key_parses_same(r in valid_ref()) {
            let v1 = r.qualified_path();
            let unversioned = format!("scope={};name={}", r.scope, r.name);
            prop_assert_eq!(v1.strip_prefix("v1:"), Some(unversioned.as_str()));
            let parsed = parse_qualified_name(&unversioned).expect("unversioned key parses");
            prop_assert_eq!(&parsed, &parse_qualified_name(&v1).expect("v1 key parses"));
            prop_assert_eq!(parsed, r);
        }

        /// Red if the legacy branch splits `projects/<scope>/<name>` at the
        /// last slash: a multi-component name would lose all but its last
        /// component to the scope.
        #[test]
        fn legacy_file_path_round_trips(r in legacy_safe_ref()) {
            let parsed = parse_qualified_name(&r.file_path()).expect("own file path parses");
            prop_assert_eq!(parsed, r);
        }
    }

    /// Pins the documented ambiguity of the legacy form, not a desired
    /// outcome: a hierarchical scope's file path splits at the first slash,
    /// so the ref does not survive. If this changes, the doc on
    /// `parse_qualified_name` must change with it.
    #[test]
    fn legacy_file_path_splits_hierarchical_scope_at_first_slash() {
        let r = MemoryRef::new(path("org/team"), MemoryName::new("mem").unwrap());
        assert_eq!(r.file_path(), "projects/org/team/mem");
        let parsed = parse_qualified_name(&r.file_path()).unwrap();
        assert_eq!(parsed.scope, path("org"));
        assert_eq!(parsed.name.as_str(), "team/mem");
        assert_ne!(parsed, r);
    }
}

#[test]
fn legacy_frontmatter_preserves_metadata_and_body_after_rewrite() {
    let raw = r#"---
id: 550e8400-e29b-41d4-a716-446655440000
name: legacy-memory
tags:
  - 'on'
  - 'null'
  - '123'
  - 'tag: value # literal'
scope:
  type: Project
  name: org/team
created_at: 2023-11-14T22:13:20Z
updated_at: 2023-11-14T22:15:00Z
source: 'import: "old" # literal'
---

# Héllo

Body: on/null # not YAML
"#;
    let memory = Memory::from_markdown(raw).unwrap();
    assert_eq!(memory.id, "550e8400-e29b-41d4-a716-446655440000");
    assert_eq!(memory.name.as_str(), "legacy-memory");
    assert_eq!(memory.metadata.scope, path("org/team"));
    assert_eq!(
        memory.metadata.tags,
        ["on", "null", "123", "tag: value # literal"]
    );
    assert_eq!(memory.metadata.created_at.timestamp(), 1_700_000_000);
    assert_eq!(memory.metadata.updated_at.timestamp(), 1_700_000_100);
    assert_eq!(
        memory.metadata.source.as_deref(),
        Some("import: \"old\" # literal")
    );
    assert_eq!(memory.content, "# Héllo\n\nBody: on/null # not YAML\n");

    let rewritten = Memory::from_markdown(&memory.to_markdown().unwrap()).unwrap();
    assert_eq!(rewritten.id, memory.id);
    assert_eq!(rewritten.name, memory.name);
    assert_eq!(rewritten.metadata.tags, memory.metadata.tags);
    assert_eq!(rewritten.metadata.scope, memory.metadata.scope);
    assert_eq!(rewritten.metadata.created_at, memory.metadata.created_at);
    assert_eq!(rewritten.metadata.updated_at, memory.metadata.updated_at);
    assert_eq!(rewritten.metadata.source, memory.metadata.source);
    assert_eq!(rewritten.content, memory.content);
}

fn markdown_with_scope(scope_yaml: &str) -> String {
    format!(
        "---\nid: legacy-id\nname: legacy-memory\ntags: []\nscope:\n{scope_yaml}\n\
         created_at: 2023-11-14T22:13:20Z\nupdated_at: 2023-11-14T22:15:00Z\n\
         ---\n\nLegacy body.\n"
    )
}

#[test]
fn unquoted_legacy_scope_names_remain_strings() {
    let names = [
        "on", "On", "ON", "off", "Off", "OFF", "yes", "Yes", "YES", "no", "No", "NO", "y", "Y",
        "n", "N", "1_000",
    ];
    for scope_type in ["Path", "Project"] {
        for name in names {
            let raw = markdown_with_scope(&format!("  type: {scope_type}\n  name: {name}"));
            let memory = Memory::from_markdown(&raw)
                .unwrap_or_else(|error| panic!("legacy scope {scope_type}/{name}: {error}"));
            match &memory.metadata.scope {
                Scope::Path(scope) => assert_eq!(scope.as_str(), name),
                Scope::Root => panic!("legacy path scope {scope_type}/{name} became root"),
            }
            let rewritten = Memory::from_markdown(&memory.to_markdown().unwrap()).unwrap();
            assert_eq!(rewritten.metadata.scope, memory.metadata.scope);
            assert_eq!(rewritten.content, "Legacy body.\n");
        }
    }
}

#[test]
fn frontmatter_scope_adapter_retains_path_validation() {
    for scope_type in ["Path", "Project"] {
        for name in ["..", "../escape", "/absolute", "invalid//path"] {
            let raw = markdown_with_scope(&format!("  type: {scope_type}\n  name: {name}"));
            assert!(
                Memory::from_markdown(&raw).is_err(),
                "invalid scope {scope_type}/{name} was accepted"
            );
        }
        let missing_name = markdown_with_scope(&format!("  type: {scope_type}"));
        assert!(Memory::from_markdown(&missing_name).is_err());
    }
}

#[test]
fn from_markdown_missing_frontmatter_fails() {
    let result = Memory::from_markdown("just plain text");
    assert!(result.is_err());
}

// --- parse_qualified_name ---

#[test]
fn test_parse_qualified_name_global() {
    let r = parse_qualified_name("global/my-memory").unwrap();
    assert_eq!(r.scope, Scope::Root);
    assert_eq!(r.name.as_str(), "my-memory");
    assert_eq!(r.qualified_path(), "v1:scope=global;name=my-memory");
}

#[test]
fn test_parse_qualified_name_project() {
    let r = parse_qualified_name("projects/my-project/my-memory").unwrap();
    assert_eq!(r.scope, path("my-project"));
    assert_eq!(r.name.as_str(), "my-memory");
    assert_eq!(r.qualified_path(), "v1:scope=my-project;name=my-memory");
}

#[test]
fn test_parse_qualified_name_nested() {
    let r = parse_qualified_name("projects/my-project/nested/memory").unwrap();
    assert_eq!(r.scope, path("my-project"));
    assert_eq!(r.name.as_str(), "nested/memory");
}

#[test]
fn test_parse_qualified_name_canonical_form() {
    let r = parse_qualified_name("scope=org/team;name=my-memory").unwrap();
    assert_eq!(r.scope, path("org/team"));
    assert_eq!(r.name.as_str(), "my-memory");
    assert_eq!(r.qualified_path(), "v1:scope=org/team;name=my-memory");
}

#[test]
fn test_parse_qualified_name_canonical_global() {
    let r = parse_qualified_name("scope=global;name=foo").unwrap();
    assert_eq!(r.scope, Scope::Root);
    assert_eq!(r.name.as_str(), "foo");
}

#[test]
fn test_parse_qualified_name_versioned_form() {
    let r = parse_qualified_name("v1:scope=org/team;name=my-memory").unwrap();
    assert_eq!(r.scope, path("org/team"));
    assert_eq!(r.name.as_str(), "my-memory");
    assert_eq!(r.qualified_path(), "v1:scope=org/team;name=my-memory");
}

#[test]
fn test_parse_qualified_name_versioned_global() {
    let r = parse_qualified_name("v1:scope=global;name=foo").unwrap();
    assert_eq!(r.scope, Scope::Root);
    assert_eq!(r.name.as_str(), "foo");
    assert_eq!(r.qualified_path(), "v1:scope=global;name=foo");
}

#[test]
fn parse_qualified_name_rejects_empty_scope() {
    assert!(parse_qualified_name("v1:scope=;name=foo").is_err());
}

#[test]
fn parse_qualified_name_rejects_empty_name() {
    assert!(parse_qualified_name("v1:scope=foo;name=").is_err());
}

/// The key-form empty check must fire for either half on its own. Without
/// it, an empty half still fails in `ScopePath`/`MemoryName` validation, so
/// only the message tells the two apart: red if `||` becomes `&&`.
#[test]
fn parse_qualified_name_empty_half_is_malformed_key() {
    for input in [
        "v1:scope=;name=x",
        "v1:scope=x;name=",
        "scope=;name=x",
        "scope=x;name=",
    ] {
        match parse_qualified_name(input) {
            Err(MemoryError::InvalidInput { reason }) => assert_eq!(
                reason,
                format!("malformed qualified name '{input}': scope or name is empty")
            ),
            other => panic!("{input:?}: expected InvalidInput, got {other:?}"),
        }
    }
}

#[test]
fn parse_qualified_name_rejects_missing_name_separator() {
    assert!(parse_qualified_name("scope=foo").is_err());
}

// --- MemoryRef ---

#[test]
fn memory_ref_qualified_path_global() {
    let r = MemoryRef::new(Scope::Root, MemoryName::new("my-mem").unwrap());
    assert_eq!(r.qualified_path(), "v1:scope=global;name=my-mem");
    assert_eq!(r.file_path(), "global/my-mem");
}

#[test]
fn memory_ref_qualified_path_project() {
    let r = MemoryRef::new(path("proj"), MemoryName::new("my-mem").unwrap());
    assert_eq!(r.qualified_path(), "v1:scope=proj;name=my-mem");
    assert_eq!(r.file_path(), "projects/proj/my-mem");
}

#[test]
fn memory_ref_qualified_path_org_team() {
    let r = MemoryRef::new(path("org/team"), MemoryName::new("my-mem").unwrap());
    assert_eq!(r.qualified_path(), "v1:scope=org/team;name=my-mem");
    assert_eq!(r.file_path(), "projects/org/team/my-mem");
}

#[test]
fn memory_ref_display() {
    let r = MemoryRef::new(path("proj"), MemoryName::new("my-mem").unwrap());
    assert_eq!(format!("{r}"), "proj:my-mem");
}

#[test]
fn memory_ref_display_global() {
    let r = MemoryRef::new(Scope::Root, MemoryName::new("foo").unwrap());
    assert_eq!(format!("{r}"), "global:foo");
}

#[test]
fn memory_mem_ref_convenience() {
    let meta = MemoryMetadata::new(path("my-project"), vec![], None);
    let mem = Memory::new("some-mem", "body", meta).unwrap();
    let r = mem.mem_ref();
    assert_eq!(r.scope, path("my-project"));
    assert_eq!(r.name.as_str(), "some-mem");
    assert_eq!(r.qualified_path(), "v1:scope=my-project;name=some-mem");
}
