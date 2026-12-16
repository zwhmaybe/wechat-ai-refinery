fn main() {
    let dec = app_lib::diag::current_dec_dir();
    let sessions = app_lib::db::list_sessions(&dec).expect("list_sessions");
    for s in &sessions {
        let msgs = match app_lib::db::dump_group(&dec, &s.id) { Ok(m) => m, Err(_) => continue };
        for m in msgs.iter().filter(|m| m.kind == "位置" || m.kind == "名片") {
            println!("=== 《{}》[{}] {} kind={} ===\n{}\n", s.name, m.time, m.sender, m.kind, m.body.chars().take(300).collect::<String>());
        }
    }
}
