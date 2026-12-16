// 导出指定会话的全部消息（查看/调试）
use std::path::PathBuf;
fn main() {
    let dec = app_lib::diag::current_dec_dir();
    let kw = std::env::args().nth(1).unwrap_or_else(|| app_lib::diag::arg_or("kw", "").into());
    let sessions = app_lib::db::list_sessions(&dec).expect("list_sessions");
    let found: Vec<_> = sessions.iter().filter(|s| s.name.contains(&kw)).collect();
    if found.is_empty() {
        println!("not found, total sessions={}", sessions.len());
        for s in sessions.iter().take(12) { println!("  cand: {}", s.name); }
        return;
    }
    for s in found {
        println!("=== {} ({}) msgs={} ===", s.name, s.id, s.msg_count);
        let msgs = app_lib::db::dump_group(&dec, &s.id).expect("dump_group");
        for m in &msgs {
            let body: String = m.body.replace('\n', " ⏎ ");
            let cut: String = if body.chars().count() > 600 { body.chars().take(600).collect::<String>() + "…" } else { body.clone() };
            println!("[{}] {} [{}] {}", m.time, m.sender, m.kind, cut);
        }
    }
}
