fn main() {
    let dec = app_lib::diag::current_dec_dir();
    let sessions = app_lib::db::list_sessions(&dec).expect("list_sessions");
    let mut shown = 0;
    for s in &sessions {
        let msgs = match app_lib::db::dump_group(&dec, &s.id) { Ok(m) => m, Err(_) => continue };
        for m in msgs.iter().filter(|m| m.kind == "卡片" || m.kind == "小程序" || m.kind == "未识别") {
            if shown >= 6 { return; }
            shown += 1;
            let b: String = m.body.chars().take(300).collect();
            println!("=== 《{}》 [{}] {} kind={} ===\n{}\n", s.name, m.time, m.sender, m.kind, b);
        }
    }
    println!("total shown={}", shown);
}
