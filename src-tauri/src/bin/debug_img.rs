use std::path::Path;

fn main() {
    let db = app_lib::diag::current_db_storage();
    let dec = app_lib::diag::current_dec_dir().to_string_lossy().to_string();
    let kh = app_lib::config::load_media_key(&db).unwrap();
    let kb = hex::decode(&kh).unwrap();
    let mut key = [0u8; 16];
    key.copy_from_slice(&kb[..16]);

    // 找「工作号」会话
    let sessions = app_lib::db::list_sessions(Path::new(&dec)).unwrap();
    for s in &sessions {
        if s.name.contains("工作号") {
            println!("session: {} ({}) msgs={}", s.name, s.id, s.msg_count);
            let msgs = app_lib::db::dump_group(Path::new(&dec), &s.id).unwrap();
            for m in &msgs {
                if m.kind == "图片" {
                    println!("  image local_id={} time={} body={}", m.local_id, m.time, m.body);
                    let cands = app_lib::media::find_media_originals(Path::new(&db), Path::new(&dec), &s.id, m.local_id);
                    println!("  候选 {} 个", cands.len());
                    for p in &cands {
                        let d = std::fs::read(p).unwrap();
                        println!("   {} ({}B) head={}", p.file_name().unwrap().to_string_lossy(), d.len(), hex::encode(&d[..8.min(d.len())]));
                        if let Some(o) = app_lib::media::decrypt_dat(&d, Some(&key)) {
                            let kh2 = &o[..8.min(o.len())];
                            let kind = if o.starts_with(&[0xFF,0xD8,0xFF]) { "jpeg" }
                                else if o.starts_with(&[0x89,0x50]) { "png" }
                                else if o.starts_with(b"wxgf") { "wxgf" }
                                else { "?" };
                            // 找 IEND / EOI 位置
                            let iend = o.windows(8).rposition(|w| w == b"IEND\xaeB`\x82");
                            let eoi = o.windows(2).rposition(|w| w == b"\xff\xd9");
                            println!("     解密 {}B kind={} head={} IEND@{:?} EOI@{:?} tail={}",
                                o.len(), kind, hex::encode(kh2), iend, eoi,
                                hex::encode(&o[o.len().saturating_sub(8)..]));
                        }
                    }
                }
            }
        }
    }
}
