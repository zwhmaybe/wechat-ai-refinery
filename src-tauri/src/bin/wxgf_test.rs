use std::path::Path;
fn main() {
    let db = app_lib::diag::current_db_storage();
    let kh = app_lib::config::load_media_key(&db).unwrap();
    let kb = hex::decode(&kh).unwrap();
    let mut key = [0u8; 16];
    key.copy_from_slice(&kb[..16]);
    let p = app_lib::diag::current_db_storage();
    let d = std::fs::read(p).unwrap();
    let o = app_lib::media::decrypt_dat(&d, Some(&key)).unwrap();
    println!("decrypted {}B head={}", o.len(), hex::encode(&o[..8.min(o.len())]));
    match app_lib::media::wxgf_to_jpeg(&o) {
        Some(j) => {
            println!("jpeg {}B head={}", j.len(), hex::encode(&j[..4.min(j.len())]));
            std::fs::write(r"D:\Code\_wx\rust_wxgf.jpg", &j).unwrap();
        }
        None => println!("wxgf_to_jpeg FAILED"),
    }
}
