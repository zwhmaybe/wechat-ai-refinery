// 直接测试：多进程 + 多样本找 V2 图片 key
use std::path::Path;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let db = args
        .get(1)
        .cloned()
        .unwrap_or_else(|| app_lib::diag::current_db_storage().to_string());
    let timeout: u64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(120);
    let samples = app_lib::media::pick_samples(Path::new(&db), 3);
    let pids = app_lib::wechat::find_weixin_pids();
    println!("pids={:?} samples={}", pids, samples.len());
    if samples.is_empty() || pids.is_empty() {
        std::process::exit(1);
    }
    let t = std::time::Instant::now();
    match app_lib::media::find_key(&pids, &samples, timeout) {
        Some(k) => println!(
            "*** KEY FOUND: {:?} hex={} in {:.1}s",
            String::from_utf8_lossy(&k),
            hex::encode(k),
            t.elapsed().as_secs_f32()
        ),
        None => println!("none in {:.1}s", t.elapsed().as_secs_f32()),
    }
}
