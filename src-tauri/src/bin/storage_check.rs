// 只读校验存储路径归一化与当前微信账号占用识别。
fn main() {
    let roots = app_lib::wechat::detect_roots();
    let dbs: Vec<String> = roots.iter().flat_map(|r| r.accounts.iter().map(|a| a.db_storage.clone())).collect();
    println!("roots={} accounts={}", roots.len(), dbs.len());
    for root in &roots {
        let root_path = std::path::Path::new(&root.path);
        for path in [root_path.to_path_buf(), root_path.parent().unwrap().to_path_buf(), std::path::PathBuf::from(&root.accounts[0].db_storage), std::path::Path::new(&root.accounts[0].db_storage).parent().unwrap().to_path_buf()] {
            let normalized = app_lib::wechat::normalize_storage_root(&path).expect("有效路径应通过校验");
            assert_eq!(normalized, root_path);
            println!("PATH OK: {} -> {}", path.display(), normalized.display());
        }
    }
    let active = app_lib::wechat::detect_logged_in_account(&dbs);
    println!("active={active:?}");
    if std::env::args().any(|a| a == "--expect-active") { assert!(active.is_some(), "应识别到正在占用会话库的微信账号"); }
}
