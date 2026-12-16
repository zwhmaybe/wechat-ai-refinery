use std::path::Path;
fn main() {
    let db = app_lib::diag::current_db_storage();
    let dec = app_lib::diag::current_dec_dir().to_string_lossy().to_string();
    let sid = "51708072779@chatroom";
    let kh = app_lib::config::load_media_key(&db).unwrap();
    let kb = hex::decode(&kh).unwrap();
    let mut key = [0u8; 16];
    key.copy_from_slice(&kb[..16]);
    for lid in [149i64, 146, 144, 142, 141, 139, 138] {
        let cands = app_lib::media::find_media_all(Path::new(&db), Path::new(&dec), sid, lid);
        let mut best: Option<(usize, String)> = None;
        for p in &cands {
            if let Ok(d) = std::fs::read(p) {
                if let Some(out) = app_lib::media::decrypt_dat(&d, Some(&key)) {
                    let renderable = out.starts_with(&[0xFF,0xD8,0xFF]) || out.starts_with(&[0x89,0x50,0x4E,0x47]);
                    let n = p.file_name().unwrap().to_string_lossy().to_string();
                    println!("  lid={lid} {n} {}B render={renderable}", out.len());
                    if renderable && best.as_ref().map(|(s,_)| out.len() > *s).unwrap_or(true) {
                        best = Some((out.len(), n));
                    }
                }
            }
        }
        println!("=> lid={lid} BEST {best:?}");
    }
}
