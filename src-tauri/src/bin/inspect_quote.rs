// 排查：引用(57) / 聊天记录(19) 消息的真实 XML
fn main() {
    let dec = app_lib::diag::current_dec_dir().to_string_lossy().to_string();
    let dec = std::path::Path::new(&dec);
    let groups = app_lib::db::list_sessions(dec).unwrap();
    let mut n57 = 0;
    let mut n19 = 0;
    for g in &groups {
        let Ok(msgs) = app_lib::db::dump_group(dec, &g.id) else { continue };
        for m in &msgs {
            let sub = m.raw_type >> 32;
            if (sub == 57 && n57 < 4) || (sub == 19 && n19 < 4) {
                if let Ok(raw) = app_lib::db::dump_msg_raw(dec, &g.id, m.local_id) {
                    if sub == 57 { n57 += 1; } else { n19 += 1; }
                    println!("===== SUB={sub} session={} lid={} body={}", g.name, m.local_id, m.body.chars().take(120).collect::<String>());
                    println!("{}", raw.raw_text.chars().take(6000).collect::<String>());
                    println!();
                }
            }
        }
    }
    println!("n57={n57} n19={n19}");
}
