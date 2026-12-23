#[path = "../src/runtime_files.rs"]
mod runtime_files;

#[test]
fn prepares_missing_kernel_cache_directory() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(
        runtime_files::prepare_kernel_cache(dir.path()).unwrap(),
        None
    );
    assert!(dir.path().join("configs").is_dir());
}
