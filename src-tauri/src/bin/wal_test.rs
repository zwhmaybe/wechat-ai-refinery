use std::path::Path;
fn main() {
    let db = app_lib::diag::current_db_storage();
    let out = r"D:\Code\_wx\wal_test";
    std::fs::create_dir_all(out).unwrap();
    let sigs = app_lib::wechat::build_sigs(Path::new(&db)).unwrap();
    let cached = app_lib::config::load_keys(&db);
    let target = sigs
        .iter()
        .find(|s| s.rel == r"message\message_0.db")
        .unwrap();
    let kh = cached.get(&target.rel).expect("no key");
    let kb = hex::decode(kh).unwrap();
    let mut key = [0u8; 32];
    key.copy_from_slice(&kb);
    let src = Path::new(&db).join(r"message\message_0.db");
    let dst = Path::new(out).join("message_0.db");
    let t = std::time::Instant::now();
    app_lib::crypto::decrypt_db(&src, &dst, &key).unwrap();
    println!("decrypt {:?}", t.elapsed());

    let con = rusqlite::Connection::open(&dst).unwrap();
    let tabs: Vec<String> = con
        .prepare("SELECT name FROM sqlite_master WHERE type='table' AND name LIKE 'Msg_%'")
        .unwrap()
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .filter_map(|x| x.ok())
        .collect();
    let mut mx = 0i64;
    for t2 in &tabs {
        if let Ok(v) = con.query_row(
            &format!("SELECT COALESCE(MAX(create_time),0) FROM \"{t2}\""),
            [],
            |r| r.get::<_, i64>(0),
        ) {
            mx = mx.max(v);
        }
    }
    drop(con);
    println!(
        "解密后最新: {}",
        chrono::DateTime::from_timestamp(mx, 0)
            .map(|d| d.with_timezone(&chrono::Local).format("%m-%d %H:%M:%S").to_string())
            .unwrap_or_default()
    );

    let t3 = std::time::Instant::now();
    match app_lib::crypto::merge_wal(&src, &dst, &key) {
        Ok(n) => println!("merge_wal {n} frames in {:?}", t3.elapsed()),
        Err(e) => println!("merge_wal ERR {e}"),
    }

    let con2 = rusqlite::Connection::open(&dst).unwrap();
    let mut mx2 = 0i64;
    for t2 in &tabs {
        if let Ok(v) = con2.query_row(
            &format!("SELECT COALESCE(MAX(create_time),0) FROM \"{t2}\""),
            [],
            |r| r.get::<_, i64>(0),
        ) {
            mx2 = mx2.max(v);
        }
    }
    println!(
        "合并WAL后最新: {}",
        chrono::DateTime::from_timestamp(mx2, 0)
            .map(|d| d.with_timezone(&chrono::Local).format("%m-%d %H:%M:%S").to_string())
            .unwrap_or_default()
    );
}
