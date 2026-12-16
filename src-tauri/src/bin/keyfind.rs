// 在进程内存里定位已知 32 字节 key 的位置（诊断用）
use std::env;

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 3 {
        eprintln!("用法: keyfind <pid> <key_hex> [private|all]");
        std::process::exit(2);
    }
    let pid: u32 = args[1].parse().expect("pid");
    let key = hex::decode(&args[2]).expect("key hex");
    if key.len() != 32 {
        panic!("key must be 32 bytes");
    }
    let private = args.get(3).map(|s| s != "all").unwrap_or(true);
    let regions = app_lib::wechat::enum_regions(pid, private);
    let total: usize = regions.iter().map(|r| r.size).sum();
    println!(
        "pid={pid} private={private} regions={} total={}MB",
        regions.len(),
        total / 1048576
    );
    let mut hits = 0;
    for reg in &regions {
        let mut off = 0usize;
        while off < reg.size {
            let want = (reg.size - off).min(8 * 1024 * 1024);
            let read_len = (want + 31).min(reg.size - off);
            if let Some(data) = app_lib::wechat::read_region_pub(pid, reg.base + off, read_len) {
                let mut i = 0usize;
                while i + 32 <= data.len() {
                    if data[i] == key[0] && &data[i..i + 32] == &key[..] {
                        let abs = reg.base + off + i;
                        println!(
                            "FOUND base=0x{:x} abs=0x{:x} align32={} align8={}",
                            reg.base,
                            abs,
                            abs % 32,
                            abs % 8
                        );
                        hits += 1;
                    }
                    i += 1;
                }
            }
            off += want;
        }
    }
    println!("hits={hits}");
}
