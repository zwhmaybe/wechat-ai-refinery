use std::path::Path;
fn main() {
    let db = app_lib::diag::current_db_storage();
    let dec = app_lib::diag::current_dec_dir().to_string_lossy().to_string();
    let kh = app_lib::config::load_media_key(&db).unwrap();
    let kb = hex::decode(&kh).unwrap();
    let mut key = [0u8; 16];
    key.copy_from_slice(&kb[..16]);

    // 工作号会话
    let sessions = app_lib::db::list_sessions(Path::new(&dec)).unwrap();
    for s in &sessions {
        if !s.name.contains("工作号") { continue; }
        let msgs = app_lib::db::dump_group(Path::new(&dec), &s.id).unwrap();
        for m in &msgs {
            if m.kind != "图片" { continue; }
            let cands = app_lib::media::find_media_originals(Path::new(&db), Path::new(&dec), &s.id, m.local_id);
            for p in &cands {
                let d = std::fs::read(p).unwrap();
                let o = app_lib::media::decrypt_dat(&d, Some(&key)).unwrap();
                let kind = if o.starts_with(&[0xFF,0xD8,0xFF]) { "jpeg" }
                    else if o.starts_with(&[0x89,0x50]) { "png" }
                    else if o.starts_with(b"wxgf") { "wxgf" } else { "?" };
                println!("工作号 lid={} file={} dec={}B kind={}", m.local_id,
                    p.file_name().unwrap().to_string_lossy(), o.len(), kind);
                if kind == "wxgf" {
                    match app_lib::media::wxgf_to_jpeg(&o) {
                        Some(j) => {
                            println!("  -> jpg {}B head={}", j.len(), hex::encode(&j[..3.min(j.len())]));
                            std::fs::write(r"D:\Code\_wx\final_work.jpg", &j).unwrap();
                        }
                        None => println!("  -> CONVERT FAILED"),
                    }
                }
            }
        }
    }
}
