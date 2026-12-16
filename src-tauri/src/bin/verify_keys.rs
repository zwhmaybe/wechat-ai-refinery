// 校验 keys.json 缓存密钥对当前库是否仍有效
use std::path::Path;

fn main() {
    let db = std::env::args().nth(1).expect("用法: verify_keys <db_storage>");
    let sigs = app_lib::wechat::build_sigs(Path::new(&db)).expect("build_sigs");
    let keys = app_lib::config::load_keys(&db);
    println!("cache entries = {}, db sigs = {}", keys.len(), sigs.len());
    let mut ok = 0;
    for s in &sigs {
        let mut hit = false;
        if let Some(kh) = keys.get(&s.rel) {
            if let Ok(kb) = hex::decode(kh) {
                if kb.len() == 32 && app_lib::wechat::verify_known(&kb, s) {
                    hit = true;
                }
            }
        }
        if hit { ok += 1; println!("OK   {}", s.rel); } else { println!("MISS {}", s.rel); }
    }
    println!("RESULT {}/{}", ok, sigs.len());
}
