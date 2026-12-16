// 测试 db 逻辑：用已解密目录列群 + 导出目标群
use std::path::Path;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        eprintln!("用法: db_test <解密目录>");
        std::process::exit(2);
    }
    let dec = &args[1];
    let groups = match app_lib::db::list_groups(Path::new(&dec)) {
        Ok(g) => g,
        Err(e) => {
            eprintln!("list_groups 失败: {e}");
            std::process::exit(1);
        }
    };
    println!("群 {} 个", groups.len());
    for g in groups.iter().take(15) {
        println!("{:>4} 条 | {} | {}", g.msg_count, g.name, g.id);
    }
    for g in &groups {
        if g.name.contains("淮安") && g.name.contains("AI") {
            println!("\n=== {} ({}) ===", g.name, g.id);
            match app_lib::db::dump_group(Path::new(&dec), &g.id) {
                Ok(msgs) => {
                    println!("消息 {} 条", msgs.len());
                    for m in msgs.iter().take(12) {
                        let b: String = m.body.chars().take(100).collect();
                        println!("[{}] {} [{}]: {}", m.time, m.sender, m.kind, b);
                    }
                }
                Err(e) => println!("dump 失败: {e}"),
            }
        }
    }
}
