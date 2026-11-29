use super::*;
#[tokio::test]
async fn shared_auth_lock_serializes_refreshers_and_recovers_stale_owners() {
    let dir=tempfile::tempdir().unwrap();let file=dir.path().join("auth.json");let path=dir.path().join("auth.json.lock");
    let first=AuthLock::acquire(&file).await.unwrap();
    assert!(tokio::time::timeout(Duration::from_millis(100),AuthLock::acquire(&file)).await.is_err());
    first.check().unwrap();drop(first);
    std::fs::create_dir(&path).unwrap();File::open(&path).unwrap().set_modified(SystemTime::now()-STALE-Duration::from_secs(1)).unwrap();
    let second=AuthLock::acquire(&file).await.unwrap();second.check().unwrap();drop(second);assert!(!path.exists());
}
#[tokio::test]
async fn shared_auth_lock_fences_a_replaced_directory_without_removing_its_new_owner() {
    let dir=tempfile::tempdir().unwrap();let file=dir.path().join("auth.json");let path=dir.path().join("auth.json.lock");
    let first=AuthLock::acquire(&file).await.unwrap();std::fs::remove_dir(&path).unwrap();
    let second=AuthLock::acquire(&file).await.unwrap();assert!(first.check().is_err());drop(first);
    assert!(path.exists());second.check().unwrap();drop(second);assert!(!path.exists());
}
