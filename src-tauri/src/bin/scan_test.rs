// 独立测试：验证内存扫描能否拿到全部库密钥
use std::path::Path;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        eprintln!("用法: scan_test <db_storage路径> [step, 默认32]");
        std::process::exit(2);
    }
    let db = &args[1];
    let step: usize = args.get(2).map(|s| s.parse().unwrap_or(32)).unwrap_or(32);

    let pid = args
        .get(6)
        .and_then(|s| s.parse::<u32>().ok())
        .or_else(app_lib::wechat::find_weixin_pid)
        .unwrap_or_else(|| {
            eprintln!("微信未运行");
            std::process::exit(1);
        });
    println!("Weixin.exe pid = {pid}");

    let sigs = app_lib::wechat::build_sigs(Path::new(&db)).expect("build_sigs 失败");
    println!("数据库 {} 个", sigs.len());

    let private = args.get(3).map(|s| s != "all").unwrap_or(true);
    let t_reg = std::time::Instant::now();
    let regions = app_lib::wechat::enum_regions(pid, private);
    let total: usize = regions.iter().map(|r| r.size).sum();
    println!("regions={} total={:.0}MB enum={:.2}s", regions.len(), total as f64/1048576.0, t_reg.elapsed().as_secs_f32());

    // 已知 key 验证（参数 4 传 hex 时启用）
    if let Some(kh) = args.get(4) {
        let kb = hex::decode(kh).expect("恶意 key hex");
        if kb.len() == 32 {
            for sig in &sigs {
                let ok = app_lib::wechat::verify_known(&kb, sig);
                if ok { println!("KNOWN KEY MATCHED: {}", sig.rel); }
            }
            println!("已用已知 key 校验 20 个库");
        }
    }

    // 基准：verify 单次成本
    {
        let cand = [0x41u8; 32];
        let t = std::time::Instant::now();
        for _ in 0..2000 { let _ = app_lib::wechat::verify_bench(&cand, &sigs); }
        println!("bench verify 2000x={:.2}s", t.elapsed().as_secs_f64());
    }

    let t0 = std::time::Instant::now();
    let last = std::sync::atomic::AtomicUsize::new(0);
    let budget: u64 = args.get(5).map(|s| s.parse().unwrap_or(0)).unwrap_or(0);
    let keys = app_lib::wechat::scan_keys(pid, &sigs, step, private, budget, |d, t| {
        let mb = d / (1024 * 1024);
        let lm = last.load(std::sync::atomic::Ordering::Relaxed);
        if mb / 32 != lm / 32 {
            last.store(d, std::sync::atomic::Ordering::Relaxed);
            println!("  scan {}/{}MB", mb, t / (1024 * 1024));
        }
    });
    println!(
        "step={step} 命中 {}/{}，耗时 {:.1}s",
        keys.len(),
        sigs.len(),
        t0.elapsed().as_secs_f32()
    );
    let mut missing = Vec::new();
    for s in &sigs {
        match keys.get(&s.rel) {
            Some(k) => println!("  OK  {} = {}", s.rel, k),
            None => missing.push(s.rel.clone()),
        }
    }
    if !missing.is_empty() {
        println!("缺失: {:?}", missing);
    }
}
