use std::path::Path;
fn main() {
    let db = app_lib::diag::current_db_storage();
    let dec = app_lib::diag::current_dec_dir().to_string_lossy().to_string();
    println!("ffmpeg: {:?}", app_lib::media::find_ffmpeg());
    let kh = app_lib::config::load_media_key(&db).unwrap();
    let kb = hex::decode(&kh).unwrap();
    let mut key = [0u8; 16];
    key.copy_from_slice(&kb[..16]);
    let sid = "51708072779@chatroom";
    for lid in [149i64, 146, 144, 142, 141] {
        let cands = app_lib::media::find_media_originals(Path::new(&db), Path::new(&dec), sid, lid);
        let mut got: Option<(usize, String)> = None;
        for p in &cands {
            if let Ok(d) = std::fs::read(p) {
                if let Some(o) = app_lib::media::decrypt_dat(&d, Some(&key)) {
                    let n = p.file_name().unwrap().to_string_lossy().to_string();
                    let kind = if o.starts_with(&[0xFF,0xD8,0xFF]) { "jpg".to_string() }
                        else if o.starts_with(&[0x89,0x50]) { "png".to_string() }
                        else if o.starts_with(b"wxgf") {
                            match app_lib::media::wxgf_to_jpeg(&o) {
                                Some(j) => format!("wxgf->jpg({}B)", j.len()),
                                None => "wxgf->FAIL".to_string(),
                            }
                        } else { format!("other:{:02x?}", &o[..4.min(o.len())]) };
                    println!("lid={lid} {n} {}B => {kind}", o.len());
                    if got.is_none() { got = Some((o.len(), n)); }
                }
            }
        }
        if got.is_none() { println!("lid={lid} NO_ORIGINAL"); }
    }
}
