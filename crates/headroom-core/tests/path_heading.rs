//! Fixtures: headroomlabs-ai/headroom@af9f752c802aa9f249aa5be89e10f3f6bccb5623
//! crates/headroom-core/tests/fixtures/lossless_reformats/{014,057}_*.json
//! (only input and python.path_heading, the two positive path-fold cases).
use headroom_core::transforms::path_heading::{
    fold_path_heading, path_heading, path_unheading, PathHeading,
};
use serde_json::Value;

#[test]
fn upstream_python_bytes_and_inverse_match() {
    let cases: Value =
        serde_json::from_str(include_str!("fixtures/path_heading_046.json")).unwrap();
    let cases = cases.as_object().unwrap();
    assert_eq!(cases.len(), 2);
    for (name, case) in cases {
        let original = case["input"].as_str().unwrap();
        let expected = case["python"]["path_heading"].as_str().unwrap();
        assert_eq!(path_heading(original), expected, "{name}");
        assert_eq!(
            PathHeading.fold(original).as_deref(),
            Some(expected),
            "{name}"
        );
        assert_eq!(
            path_unheading(expected, original.len(), false).as_deref(),
            Some(original),
            "{name}"
        );
        assert!(path_unheading(expected, original.len() - 1, false).is_none());
    }
}

#[test]
fn refuses_non_listings_and_inflation() {
    for original in [
        "",
        "\n",
        "src/file",
        "a/x\nb/y",
        "dir1/\ndir2/\n",
        "a/b\nunrelated text\na/c",
        "a/b\n\ta/d",
        "a/b:12:foo\na/c:13:bar",
        "{{/if}}\n{{/each}}\n",
        "</html>\n</body>",
        "&lt;/html&gt;\n&lt;/body&gt;",
        "../../x/y\n../../x/z",
        "/file1\n/file2",
        "./file1\n./file2",
        "src//a\nsrc//b",
        "src/a\r\nsrc/b\r\n",
        "x/y\n   \nx/z",
        "src/a\nsrc/b\nnot-a-file",
        "long-dir/\nx\ny",
        "a/b;\na/c;",
        "path/a b\npath/c d",
        "C:\\src\\a\nC:\\src\\b",
    ] {
        assert_eq!(PathHeading.fold(original), None, "{original:?}");
        assert_eq!(PathHeading.fold_listing(original), None, "{original:?}");
        assert_eq!(fold_path_heading(original), original);
    }
    // The raw compatibility primitive can grow; the publishable one cannot.
    assert_eq!(path_heading("a/x\nb/y"), "a/\nx\nb/\ny");
}

#[test]
fn blank_lines_reset_groups_and_keep_trailing_newlines() {
    for suffix in ["", "\n", "\n\n"] {
        let original =
            format!("\n./src/t/a.rs\n./src/t/b.rs\n\n./src/t/c.rs\n./src/t/d.rs{suffix}");
        let expected = format!("\n./src/t/\na.rs\nb.rs\n\n./src/t/\nc.rs\nd.rs{suffix}");
        assert_eq!(fold_path_heading(&original), expected);
        assert_eq!(
            path_unheading(&expected, original.len(), false),
            Some(original)
        );
    }
}

#[test]
fn relative_absolute_and_unicode_paths_recover_exact_bytes() {
    for dir in [
        "../lib/",
        "/usr/share/",
        "./src/",
        "app/[slug]/",
        "日本語/𠮷/",
        "_/.hidden/",
    ] {
        let original = format!("{dir}README\n{dir}λ.md\n");
        let expected = format!("{dir}\nREADME\nλ.md\n");
        assert_eq!(fold_path_heading(&original), expected);
        assert_eq!(path_unheading(&expected, original.len() - 1, false), None);
        assert_eq!(
            path_unheading(&expected, original.len(), false),
            Some(original)
        );
    }
}

#[test]
fn backslash_is_a_separator_only_for_known_listings() {
    for root in ["", ".\\", "..\\"] {
        let original = format!("{root}src\\bin\\a.rs\n{root}src\\bin\\b.rs\n");
        assert_eq!(PathHeading.fold(&original), None);
        let fold = PathHeading.fold_listing(&original).unwrap();
        assert!(fold.backslash);
        assert_eq!(fold.text, format!("{root}src\\bin\\\na.rs\nb.rs\n"));
        assert_eq!(fold.unfold(), Some(original));
    }
    assert_eq!(PathHeading.fold("invoice\\d$\ninvoice\\w$"), None);
}

#[test]
fn mixed_separators_choose_the_shorter_reversible_candidate() {
    let grouped = "headroom/cli\\a\nheadroom/cli\\b\nheadroom/cli\\c\nheadroom/proxy\\a\nheadroom/proxy\\b\nheadroom/proxy\\c\n";
    let mixed = PathHeading.fold_listing(grouped).unwrap();
    assert!(mixed.backslash);
    assert_eq!(
        mixed.text,
        "headroom/cli\\\na\nb\nc\nheadroom/proxy\\\na\nb\nc\n"
    );
    assert_eq!(mixed.unfold().as_deref(), Some(grouped));

    let alternating = "src/bin\\a\nsrc/lib\\b\nsrc/bin\\c\nsrc/lib\\d";
    let slash = PathHeading.fold_listing(alternating).unwrap();
    assert!(!slash.backslash);
    assert_eq!(slash.text, "src/\nbin\\a\nlib\\b\nbin\\c\nlib\\d");
    assert_eq!(slash.unfold().as_deref(), Some(alternating));
}

#[test]
fn decoder_bounds_expansion_and_leaves_lonely_headings_intact() {
    let huge = format!("{}/\n{}", "a".repeat(128 * 1024), "z\n".repeat(4096));
    assert_eq!(path_unheading(&huge, huge.len(), false), None);
    for original in ["", "\n", "dir/", "dir/\n", "dir/\n\nfile", "dir/\nfoo/file"] {
        assert_eq!(
            path_unheading(original, original.len(), false).as_deref(),
            Some(original)
        );
    }
}

#[test]
fn short_combinations_always_roundtrip_or_pass_through() {
    let lines = [
        "", "a/b", "../src/a", "a/c", "dir/", "src\\a", "src\\b", "a/b:1:x", "text", "src/a",
        "odd/\r",
    ];
    for a in lines {
        for b in lines {
            for c in lines {
                for suffix in ["", "\n"] {
                    let original = format!("{a}\n{b}\n{c}{suffix}");
                    if let Some(fold) = PathHeading.fold(&original) {
                        assert!(fold.len() < original.len());
                        assert_eq!(
                            path_unheading(&fold, original.len(), false).as_ref(),
                            Some(&original)
                        );
                    }
                    if let Some(fold) = PathHeading.fold_listing(&original) {
                        assert!(fold.text.len() < original.len());
                        assert_eq!(fold.unfold(), Some(original));
                    }
                }
            }
        }
    }
}
