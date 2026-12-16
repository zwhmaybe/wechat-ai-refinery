
use std::path::Path;

fn main() {
    let db = app_lib::diag::current_db_storage();
    let dec = app_lib::diag::current_dec_dir().to_string_lossy().to_string();
    let sid = "51708072779@chatroom";
    let key_hex = app_lib::config::load_media_key(&db).unwrap();
    let kb = hex::decode(&key_hex).unwrap();
    let mut key = [0u8; 16];
    key.copy_from_slice(&kb[..16]);
    for lid in [12i64, 19, 23, 24, 25, 26, 31, 32, 41, 42, 43] {
        match app_lib::media::find_media_by_msg(Path::new(&db), Path::new(&dec), sid, lid, false) {
            Some(p) => {
                let data = std::fs::read(&p).unwrap();
                match app_lib::media::decrypt_dat(&data, Some(&key)) {
                    Some(d) => println!("lid={lid} OK {} -> {} bytes head={}", p.file_name().unwrap().to_string_lossy(), d.len(), hex::encode(&d[..4.min(d.len())])),
                    None => println!("lid={lid} DECRYPT FAIL {}", p.file_name().unwrap().to_string_lossy()),
                }
            }
            None => println!("lid={lid} -> None"),
        }
    }
}
