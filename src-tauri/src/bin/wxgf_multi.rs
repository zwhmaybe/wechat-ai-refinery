// 并发转多张 wxgf，验证不互相覆盖
fn main() {
    let db = app_lib::diag::current_db_storage();
    let kh = app_lib::config::load_media_key(&db).unwrap();
    let kb = hex::decode(&kh).unwrap();
    let mut key = [0u8; 16];
    key.copy_from_slice(&kb[..16]);

    let files = [
        app_lib::diag::current_db_storage(),
        app_lib::diag::current_db_storage(),
        app_lib::diag::current_db_storage(),
    ];
    let handles: Vec<_> = files
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let path = p.to_string();
            std::thread::spawn(move || {
                let d = std::fs::read(&path).unwrap();
                let o = app_lib::media::decrypt_dat(&d, Some(&key)).unwrap();
                let j = app_lib::media::wxgf_to_jpeg(&o);
                match j {
                    Some(b) => {
                        let out = format!(r"D:\Code\_wx\multi_{i}.jpg");
                        std::fs::write(&out, &b).unwrap();
                        println!("[{i}] OK {}B -> {out}", b.len());
                    }
                    None => println!("[{i}] FAILED"),
                }
            })
        })
        .collect();
    for h in handles { h.join().unwrap(); }
}
