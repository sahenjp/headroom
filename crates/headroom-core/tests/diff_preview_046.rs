//! Regression checks for the diff preview and the independent local store key.
use headroom_core::ccr::ccr_hash;
use headroom_core::transforms::{DiffCompressor, DiffCompressorConfig};

fn preview(radius: usize) -> DiffCompressor {
    DiffCompressor::new(DiffCompressorConfig {
        min_lines_for_ccr: 0,
        max_context_lines: radius,
        ..Default::default()
    })
}

#[test]
fn splits_disjoint_runs_without_counting_them_as_extra_original_hunks() {
    let input = "commit test\n\n    preserve me\n\ndiff --git a/x b/x\n--- a/x\n+++ b/x\n\
                 @@ -41,8 +41,8 @@ method\n a\n-old1\n+new1\n b\n c\n d\n e\n-old2\n+new2\n f";
    let r = preview(1).compress(input, "");
    assert_eq!(r.compressed, "commit test\n\n    preserve me\n\ndiff --git a/x b/x\n--- a/x\n+++ b/x\n\
        @@ -41,3 +41,3 @@ method\n a\n-old1\n+new1\n b\n@@ -46,3 +46,3 @@ method\n e\n-old2\n+new2\n f\n\
        [1 files changed, +2 -2 lines]");
    assert_eq!(
        (r.hunks_kept, r.hunks_removed, r.additions, r.deletions),
        (1, 0, 2, 2)
    );
    assert!(r.cache_key.is_none());
}

#[test]
fn loss_and_legacy_hint_are_visible_but_never_selected_as_a_storage_key() {
    let input = format!(
        "diff --git a/run b/run\nnew file mode 100755\n--- /dev/null\n+++ b/run\n@@ -0,0 +1 @@\n+changed\n{}",
        " trailing detail\n".repeat(56));
    let engine = DiffCompressor::default();
    let (r, stats) = engine.compress_with_stats(&input, "");
    assert_eq!(stats.file_mode_normalizations.len(), 1);
    assert_eq!(stats.file_mode_normalizations[0].1, "new file mode 100755");
    assert!(stats.cache_key_emitted);
    assert_eq!(
        r.compressed_line_count + 1,
        r.compressed.split('\n').count()
    );
    let hint = r.cache_key.unwrap();
    assert_eq!(hint, "e0550a86f44f653337c05757");
    assert!(r
        .compressed
        .ends_with(&format!("Retrieve full diff: hash={hint}]")));
    let local = engine.compress_for_ccr(&input, "");
    assert!(local.compressed.contains("new file mode 100755"));
    assert_eq!(local.cache_key, Some(ccr_hash(&input)));
    assert!(!local.compressed.contains(&hint));
    let without = DiffCompressor::new(DiffCompressorConfig {
        min_compression_ratio_for_ccr: 0.0,
        ..Default::default()
    })
    .compress(&input, "");
    assert!(without.cache_key.is_none());
    assert_eq!(
        r.compressed.rsplit_once('\n').unwrap().0,
        without.compressed
    );
}

#[test]
fn cap_retains_endpoints_and_query_relevant_middle_hunks() {
    let mut patch = "diff --git a/x b/x\n--- a/x\n+++ b/x\n".to_owned();
    for (i, value) in ["first", "plain", "検証に成功", "last"]
        .into_iter()
        .enumerate()
    {
        let line = i * 10 + 1;
        patch.push_str(&format!("@@ -{line} +{line} @@\n-before\n+{value}\n"));
    }
    let engine = DiffCompressor::new(DiffCompressorConfig {
        min_lines_for_ccr: 0,
        max_hunks_per_file: 3,
        ..Default::default()
    });
    let (r, stats) = engine.compress_with_stats(&patch, "検証結果");
    assert!(r.compressed.contains("+検証に成功") && !r.compressed.contains("+plain"));
    assert!(r.compressed.contains("+first") && r.compressed.contains("+last"));
    assert_eq!((r.hunks_kept, stats.hunks_dropped), (3, 1));
    assert!(r.compressed.contains("1 hunks omitted"));
    assert!(engine.compress(&patch, "").compressed.contains("+plain"));
}

#[test]
fn preserves_malformed_extra_edits_and_handles_maximum_context() {
    let raw = "diff --git a/x b/x\n@@ -1 +1 @@\n-before\n+after\n-omitted\n+added";
    assert!(preview(0).compress(raw, "").compressed.starts_with(raw));
    let raw = "diff --git a/x b/x\n@@ -1,2 +1,2 @@\n same\n-before\n+after\n";
    assert!(preview(usize::MAX)
        .compress(raw, "")
        .compressed
        .starts_with(raw));
    assert_eq!(
        preview(usize::MAX).compress_for_ccr(raw, "").compressed,
        raw
    );
}

#[test]
fn combined_deletion_and_signature_are_kept_without_surplus_context() {
    let raw =
        "diff --cc x\n--- a/x\n+++ b/x\n@@@ -1,3 -1,4 +1,3 @@@\n  a\n -old\n  b\n  c\n-- \n3.0.0\n";
    let r = preview(0).compress(raw, "");
    assert!(r
        .compressed
        .contains("@@@ -2,0 -2,1 +2,0 @@@\n -old\n-- \n3.0.0"));
    assert_eq!(r.hunks_kept, 1);
}
