fn main() {
    let dec = app_lib::diag::current_dec_dir();
    let sessions = app_lib::db::list_sessions(&dec).expect("list_sessions");
    println!("sessions={}", sessions.len());
    for s in &sessions {
        let msgs = match app_lib::db::dump_group(&dec, &s.id) { Ok(m) => m, Err(_) => continue };
        let vs: Vec<_> = msgs.iter().filter(|m| m.kind == "语音").collect();
        if !vs.is_empty() {
            println!("会话《{}》({}) 语音 {} 条", s.name, s.id, vs.len());
            for v in vs.iter().take(3) {
                println!("  [{}] {} local_id={} len={}", v.time, v.sender, v.local_id, v.body.chars().count());
            }
        }
    }
}
