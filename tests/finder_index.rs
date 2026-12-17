#![cfg(unix)]
use serde_json::Value;
use std::{fs, path::Path, process::Command};

fn invoke(root: &Path, args: &[&str]) -> Value {
    let result = Command::new(env!("CARGO_BIN_EXE_vcli"))
        .env_clear()
        .env("HOME", root)
        .env("VB_SKILL_FINDER_DIR", root.join("doc"))
        .env("VB_CACHE_DIR", root.join("cache"))
        .args(args)
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    serde_json::from_slice(&result.stdout).unwrap()
}

#[test]
fn exact_index_handles_duplicates_misses_mutation_and_damage() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let dir = root.join("doc");
    fs::create_dir(&dir).unwrap();
    let first = dir.join("one.fnd");
    let second = dir.join("two.fnd");
    fs::write(&first, r#"("abc" "first" "中文") ("abc" "again" "text")"#).unwrap();
    fs::write(
        &second,
        r#"("abc" "last" "text") ("foobar" "more" "other")"#,
    )
    .unwrap();
    let absent = ["skill", "find", "foo", "--mode", "exact"];
    for _ in 0..2 {
        assert_eq!(invoke(root, &absent)["count"], 0);
        assert!(!root.join("cache/virtuoso_bridge/finder-search-v1").exists());
    }
    let exact = ["skill", "find", "abc", "--mode", "exact"];
    let cold = invoke(root, &exact);
    assert_eq!(cold["count"], 3);
    assert_eq!(invoke(root, &exact), cold);
    let info = ["skill", "info", "abc"];
    assert_eq!(invoke(root, &info)["syntax"], cold["entries"][0]["syntax"]);
    let miss = invoke(root, &["skill", "info", "foo"]);
    assert_eq!(miss["entries_loaded"], 4);
    assert_eq!(miss["suggestions"], serde_json::json!(["foobar"]));
    let cache = root.join("cache/virtuoso_bridge/finder-index-v1");
    let index = fs::read_dir(&cache)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let mut damaged = fs::read(&index).unwrap();
    damaged[64] ^= 1;
    fs::write(&index, damaged).unwrap();
    assert_eq!(invoke(root, &exact), cold);
    fs::write(&first, r#"("xyz" "first" "中文") ("xyz" "again" "text")"#).unwrap();
    assert_eq!(invoke(root, &exact)["count"], 1);
    fs::remove_file(&second).unwrap();
    assert_eq!(invoke(root, &info)["found"], false);
    fs::write(&second, r#"("abc" "new" "changed")"#).unwrap();
    assert_eq!(invoke(root, &info)["syntax"], "new");
    fs::remove_dir_all(&cache).unwrap();
    fs::write(&cache, b"not a directory").unwrap();
    assert_eq!(invoke(root, &info)["syntax"], "new");
}

#[test]
fn repeated_search_preserves_order_and_invalidates_empty_and_partial_results() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let dir = root.join("doc");
    fs::create_dir(&dir).unwrap();
    let a = dir.join("a.fnd");
    let b = dir.join("b.fnd");
    fs::write(&a, r#"("dbB" "1" "hidden") ("dbB" "2" "hidden")"#).unwrap();
    fs::write(&b, r#"("dbZ" "3" "hidden")"#).unwrap();
    let args = ["skill", "find", "db", "--limit", "2"];
    let initial = invoke(root, &args);
    assert_eq!(initial["entries"][1]["syntax"], "2");
    assert_eq!(invoke(root, &args), initial);
    let cache = root.join("cache/virtuoso_bridge/finder-search-v1");
    let file = fs::read_dir(&cache)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    fs::write(&file, b"bad").unwrap();
    assert_eq!(invoke(root, &args), initial);
    assert!(fs::metadata(file).unwrap().len() > 64);
    let empty = ["skill", "find", "hidden"];
    assert_eq!(invoke(root, &empty)["count"], 0);
    assert_eq!(invoke(root, &empty)["count"], 0);
    assert_eq!(
        invoke(root, &["skill", "find", "hidden", "--include-desc"])["count"],
        3
    );
    let miss = ["skill", "info", "db"];
    for _ in 0..2 {
        let response = invoke(root, &miss);
        assert_eq!(
            response["suggestions"],
            serde_json::json!(["dbB", "dbB", "dbZ"])
        );
        assert_eq!(response["entries_loaded"], 3);
    }
    fs::write(&b, r#"("dbA" "4" "hidden") ("hidden" "5" "text")"#).unwrap();
    assert_eq!(invoke(root, &args)["entries"][0]["syntax"], "4");
    assert_eq!(invoke(root, &empty)["count"], 1);
    assert_eq!(invoke(root, &miss)["entries_loaded"], 4);
    fs::remove_dir_all(&cache).unwrap();
    fs::write(cache, "blocked").unwrap();
    assert_eq!(invoke(root, &args)["entries"][0]["syntax"], "4");
}
