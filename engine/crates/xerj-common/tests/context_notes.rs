use xerj_common::context_notes::{nearest_context, normalize_rel_path, ContextNote, ScopeKind};

fn note(kind: ScopeKind, prefix: &str, path: &str, text: &str) -> ContextNote {
    ContextNote::new(
        kind,
        prefix,
        path,
        (kind == ScopeKind::Folder).then_some("/repo"),
        text,
    )
    .unwrap()
}

#[test]
fn context_deepest_ancestor_wins_and_folder_overrides_prefix() {
    let notes = vec![
        note(ScopeKind::Prefix, "my-proj", "", "default"),
        note(ScopeKind::Folder, "my-proj", "", "root"),
        note(ScopeKind::Folder, "my-proj", "notes", "parent"),
        note(ScopeKind::Folder, "my-proj", "notes/2024", "child"),
    ];
    for (path, expected) in [
        ("other/a", "root"),
        ("notes/a", "parent"),
        ("notes/2024/a", "child"),
    ] {
        assert_eq!(
            nearest_context(&notes, "my-proj", Some("/repo"), path)
                .unwrap()
                .unwrap()
                .text,
            expected
        );
    }
    assert!(nearest_context(&notes, "my", Some("/repo"), "notes/a")
        .unwrap()
        .is_none());
}

#[test]
fn context_segment_boundary_and_unicode_paths() {
    let notes = vec![
        note(ScopeKind::Prefix, "my-proj", "", "default"),
        note(ScopeKind::Folder, "my-proj", "/notes/", "parent"),
        note(ScopeKind::Folder, "my-proj", "筆記/会議/", "unicode"),
    ];
    assert_eq!(
        nearest_context(&notes, "my-proj", Some("/repo"), "/notes-archive/a")
            .unwrap()
            .unwrap()
            .text,
        "default"
    );
    assert_eq!(
        nearest_context(&notes, "my-proj", Some("/repo"), "筆記/会議/a.md")
            .unwrap()
            .unwrap()
            .text,
        "unicode"
    );
    assert_eq!(notes[1].rel_path, "notes");
}

#[test]
fn context_path_normalization_rejects_parent_components() {
    assert_eq!(normalize_rel_path("/notes/./2024//").unwrap(), "notes/2024");
    for path in ["../notes", "notes/../archive", "notes/..", "notes/\u{1b}"] {
        assert!(normalize_rel_path(path).is_err(), "accepted {path:?}");
    }
}

#[test]
fn context_validation_is_utf8_bounded_and_normalizes_crlf() {
    for text in [
        "",
        " \n\t ",
        "bad\u{1b}[31m",
        "bad\0",
        "bad\t",
        "bad\u{85}",
        "bad\r",
    ] {
        assert!(
            ContextNote::new(ScopeKind::Prefix, "p", "", None, text).is_err(),
            "accepted {text:?}"
        );
    }
    assert!(ContextNote::new(ScopeKind::Prefix, "p", "", None, &"é".repeat(2049)).is_err());
    assert!(ContextNote::new(ScopeKind::Prefix, "p", "", None, &"é".repeat(2048)).is_ok());
    assert_eq!(note(ScopeKind::Prefix, "p", "", "a\r\nb").text, "a\nb");
}

#[test]
fn context_scope_and_equal_best_ambiguity_are_rejected() {
    assert!(ContextNote::new(ScopeKind::Prefix, "p", "notes", None, "x").is_err());
    assert!(ContextNote::new(ScopeKind::Folder, "p", "notes", None, "x").is_err());
    for prefix in ["", "p,*", "p/notes", "Upper", "p_other"] {
        assert!(ContextNote::new(ScopeKind::Prefix, prefix, "", None, "x").is_err());
    }
    let first = note(ScopeKind::Folder, "p", "notes", "one");
    let mut second = first.clone();
    second.root = Some("/other".into());
    assert!(nearest_context(&[first.clone(), second], "p", None, "notes/a").is_err());
    assert!(nearest_context(&[first.clone(), first], "p", Some("/repo"), "notes/a").is_err());
}

#[test]
fn context_ids_are_unambiguous_stable_and_ignore_text() {
    let a = note(ScopeKind::Folder, "my-proj", "notes/", "one");
    let b = note(ScopeKind::Folder, "my-proj", "/notes", "two");
    assert_eq!(a.id(), b.id());
    assert_ne!(a.id(), note(ScopeKind::Prefix, "my-proj", "", "one").id());
    assert_ne!(
        a.id(),
        note(ScopeKind::Folder, "my", "proj/notes", "one").id()
    );
    assert_eq!(a.id().len(), 64);
}

#[test]
fn context_deeper_note_resolves_duplicate_less_specific_defaults() {
    let notes = vec![
        note(ScopeKind::Prefix, "p", "", "one"),
        note(ScopeKind::Prefix, "p", "", "two"),
        note(ScopeKind::Folder, "p", "notes", "selected"),
    ];
    assert_eq!(
        nearest_context(&notes, "p", Some("/repo"), "notes/a")
            .unwrap()
            .unwrap()
            .text,
        "selected"
    );
}

#[test]
fn context_raw_input_limit_precedes_crlf_normalization() {
    assert!(ContextNote::new(
        ScopeKind::Prefix,
        "p",
        "",
        None,
        &("x".repeat(4095) + "\r\n")
    )
    .is_err());
}

#[test]
fn context_search_scope_excludes_only_matching_companion_selectors() {
    use xerj_common::context_notes::search_scope;
    for scope in ["*", "autoindex-*", "a*", "autoindex-context", "project-*,*"] {
        assert!(
            search_scope(scope).ends_with(",-autoindex-context"),
            "{scope}"
        );
    }
    assert_eq!(search_scope("project-*"), "project-*");
    assert_eq!(search_scope("unrelated"), "unrelated");
}

#[test]
fn context_shared_text_and_meatl_renderers_preserve_the_note() {
    use xerj_common::xccode::render::{render_answer, AnswerFormat, AnswerHit, AnswerOpts};
    let hit = AnswerHit {
        loc: "notes/a.rs:1".into(),
        path: "notes/a.rs".into(),
        context: Some(note(ScopeKind::Folder, "p", "notes", "parent context")),
        ..AnswerHit::default()
    };
    for format in [
        AnswerFormat::Cli,
        AnswerFormat::Lean,
        AnswerFormat::Meatl,
        AnswerFormat::MeatlPassage,
    ] {
        let text = render_answer(
            std::slice::from_ref(&hit),
            &AnswerOpts {
                format,
                snippet_chars: 200,
                show_score: false,
                more_hint: None,
                max_lines: None,
            },
        );
        assert!(text.contains("parent context"), "{text}");
    }
    let empty = serde_json::to_value(AnswerHit::default()).unwrap();
    assert!(empty.get("context").is_none());
}
