fn main() {
    let db = app_lib::diag::current_db_storage();
    let kh = app_lib::config::load_media_key(&db).unwrap();
    let kb = hex::decode(&kh).unwrap();
    let mut key = [0u8; 16];
    key.copy_from_slice(&kb[..16]);
    let p = app_lib::diag::current_db_storage();
    let d = std::fs::read(p).unwrap();
    let o = app_lib::media::decrypt_dat(&d, Some(&key)).unwrap();

    // 复刻 Rust 的扫描逻辑并打印结果
    let mut i = 4usize;
    let mut found = Vec::new();
    while i + 5 < o.len() {
        if o[i..i + 4] == [0, 0, 0, 1] {
            let t = (o[i + 4] >> 1) & 0x3F;
            found.push((i, t, 4));
            i += 4;
        } else if o[i..i + 3] == [0, 0, 1] {
            let t = (o[i + 3] >> 1) & 0x3F;
            found.push((i, t, 3));
            i += 3;
        } else {
            i += 1;
        }
        if found.len() > 25 { break; }
    }
    println!("Rust 扫描到的 NAL:");
    for (off, t, n) in &found {
        let name = match *t { 32 => "VPS", 33 => "SPS", 34 => "PPS", 19 => "IDR", 20 => "IDR2", 1 => "TRAIL", _ => "" };
        println!("  off={off} type={t} {name} startcode={n}B");
    }
    let first_vps = found.iter().find(|(_, t, _)| *t == 32).map(|(o, _, _)| *o);
    println!("第一个 VPS offset = {:?}", first_vps);
    println!("总长 {}", o.len());
}
