fn main() {
    let dec = app_lib::diag::current_dec_dir();
    let sessions = app_lib::db::list_sessions(&dec).expect("list_sessions");
    let mut shown = 0;
    for s in &sessions {
        let msgs = match app_lib::db::dump_group(&dec, &s.id) { Ok(m) => m, Err(_) => continue };
        for m in msgs.iter().filter(|m| m.kind == "卡片") {
            let b = &m.body;
            // 找出非引用类卡片：含 <appmsg 但 type=19/合并转发/文件
            if b.contains("聊天记录") || b.contains("合并") {
                if shown >= 3 { return; }
                shown += 1;
                println!("=== 《{}》 [{}] ===\n{}\n", s.name, m.time, b.chars().take(500).collect::<String>());
            }
        }
    }
    println!("shown={}", shown);
}
