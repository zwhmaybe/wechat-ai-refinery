fn main() {
    let db = app_lib::diag::current_db_storage();
    let kh = app_lib::config::load_media_key(&db).unwrap();
    let kb = hex::decode(&kh).unwrap();
    let mut key = [0u8; 16];
    key.copy_from_slice(&kb[..16]);
    let p = app_lib::diag::current_db_storage();
    let d = std::fs::read(p).unwrap();
    let o = app_lib::media::decrypt_dat(&d, Some(&key)).unwrap();
    println!("decoded {}B", o.len());

    println!("ffmpeg = {:?}", app_lib::media::find_ffmpeg());

    // 存 34 与 503 两个 payload 到磁盘，供外部对比
    std::fs::write(r"D:\Code\_wx\rust_pl34.hevc", &o[34..]).unwrap();
    std::fs::write(r"D:\Code\_wx\rust_pl503.hevc", &o[503..]).unwrap();
    println!("wrote rust_pl34.hevc ({}B) / rust_pl503.hevc ({}B)", o.len()-34, o.len()-503);

    // 直接调 ffmpeg 用 off34
    let ff = app_lib::media::find_ffmpeg().unwrap();
    let out = r"D:\Code\_wx\rust_ff34.jpg";
    let st = std::process::Command::new(&ff)
        .args(["-y","-f","hevc","-i",r"D:\Code\_wx\rust_pl34.hevc","-update","1","-q:v","2",out])
        .status().unwrap();
    println!("ff34 status={:?} out={}B", st, std::fs::metadata(out).map(|m| m.len()).unwrap_or(0));
}
