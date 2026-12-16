// 验证消息分库遍历：列出全部分库、每库 Msg 表数、会话总数与样本会话条数
use std::path::Path;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        eprintln!("用法: msg_shards <解密目录>");
        std::process::exit(2);
    }
    let dec = Path::new(&args[1]);

    let dbs = app_lib::db::message_dbs(dec);
    println!("分库 {} 个:", dbs.len());
    for p in &dbs {
        let con = rusqlite::Connection::open(p).unwrap();
        let n: i64 = con
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name LIKE 'Msg_%'",
                [],
                |r| r.get(0),
            )
            .unwrap_or(-1);
        println!(
            "  {} -> {} 张 Msg 表",
            p.file_name().unwrap().to_string_lossy(),
            n
        );
    }

    match app_lib::db::list_sessions(dec) {
        Ok(s) => {
            let total: i64 = s.iter().map(|x| x.msg_count).sum();
            println!("会话 {} 个, msg_count 合计 {} 条", s.len(), total);
            if let Some(first) = s.iter().filter(|x| x.msg_count > 0).max_by_key(|x| x.msg_count) {
                let msgs = app_lib::db::dump_group(dec, &first.id).unwrap_or_default();
                println!(
                    "样本会话「{}」list_sessions={} 条, dump_group={} 条",
                    first.name,
                    first.msg_count,
                    msgs.len()
                );
                if let Some(m) = msgs.last() {
                    let body: String = m.body.chars().take(60).collect();
                    println!("  最后一条: [{}] {}: {}", m.time, m.sender, body);
                }
            }
            // 公众号会话验证：消息在 biz_message_*.db，旧实现会返回 0 条
            if let Some(official) = s.iter().find(|x| x.kind == "official" && x.msg_count > 0) {
                let msgs = app_lib::db::dump_group(dec, &official.id).unwrap_or_default();
                println!(
                    "公众号「{}」list_sessions={} 条, dump_group={} 条",
                    official.name,
                    official.msg_count,
                    msgs.len()
                );
                if let Some(m) = msgs.last() {
                    let body: String = m.body.chars().take(60).collect();
                    println!("  最后一条: [{}] {}", m.time, body);
                }
            }
        }
        Err(e) => println!("list_sessions 失败: {e}"),
    }
}
