// 测试 media::decrypt_v2（用当前缓存的图片 key）
use std::path::Path;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let dat = args.get(1).cloned().unwrap_or_else(|| {
        app_lib::diag::current_db_storage().into()
    });
    let cfg = app_lib::config::load();
    let _ = cfg;
    let key_hex = app_lib::config::load_media_key(
        &app_lib::diag::current_db_storage(),
    )
    .expect("无缓存 key");
    let kb = hex::decode(key_hex).expect("key hex");
    let mut key = [0u8; 16];
    key.copy_from_slice(&kb[..16]);
    let data = std::fs::read(&dat).expect("读 .dat");
    match app_lib::media::decrypt_v2(&data, &key) {
        Some(d) => {
            let out = Path::new("D:\\Code\\_wx\\test_rust_out.bin");
            std::fs::write(out, &d).unwrap();
            println!(
                "decoded {} bytes head={} tail={}",
                d.len(),
                hex::encode(&d[..8.min(d.len())]),
                hex::encode(&d[d.len().saturating_sub(12)..])
            );
        }
        None => println!("decrypt_v2 returned None"),
    }
}
