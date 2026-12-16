fn main() {
    let db = app_lib::diag::current_db_storage();
    let dec = app_lib::diag::current_dec_dir().to_string_lossy().to_string();
    let sid = "56030522701@chatroom";
    let con = rusqlite::Connection::open(std::path::Path::new(&dec).join("message").join("message_resource.db")).unwrap();
    for lid in [408i64, 548, 594, 685] {
        let sizes: Vec<i64> = con.prepare("SELECT d.size FROM MessageResourceDetail d JOIN MessageResourceInfo i ON d.message_id=i.message_id WHERE i.message_local_id=?1 AND d.size>0").unwrap()
            .query_map([lid], |r| r.get::<_, i64>(0)).unwrap().filter_map(|x| x.ok()).collect();
        let vdir = std::path::Path::new(&db).parent().unwrap().join("msg").join("video");
        let mut files: Vec<(u64, std::path::PathBuf)> = Vec::new();
        app_lib::media::collect_files_pub(&vdir, &mut files, 0);
        let mut hit = None;
        for sz in &sizes {
            for (fsz, p) in &files {
                if *fsz as i64 == *sz {
                    let name = p.file_name().map(|x| x.to_string_lossy().to_string()).unwrap_or_default();
                    if name.ends_with(".jpg") { hit = Some((sz, name)); break; }
                }
            }
            if hit.is_some() { break; }
        }
        println!("lid={lid} sizes={:?} -> {:?}", sizes, hit);
    }
}
