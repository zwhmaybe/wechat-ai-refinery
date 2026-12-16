// 回归：全量消息扫描，检查正文是否还有 XML 泄漏
fn main() {
    let dec = app_lib::diag::current_dec_dir().to_string_lossy().to_string();
    let dec = std::path::Path::new(&dec);
    let groups = app_lib::db::list_sessions(dec).unwrap();
    let mut total = 0usize;
    let mut leaks = 0usize;
    let mut unparsed = 0usize;
    for g in &groups {
        let Ok(msgs) = app_lib::db::dump_group(dec, &g.id) else { continue };
        for m in &msgs {
            total += 1;
            if !m.parsed {
                unparsed += 1;
            }
            let b = &m.body;
            if b.contains("<contentattr") || b.contains("<refermsg") || b.contains("<appmsg") || b.contains("<msg>") {
                leaks += 1;
                if leaks <= 20 {
                    println!("LEAK group={} lid={} type={} body={}", g.name, m.local_id, m.raw_type, m.body.chars().take(200).collect::<String>());
                }
            }
            if m.raw_type >> 32 == 57 && b.contains("[图片]") {
                println!("QUOTE-IMG group={} lid={} body={}", g.name, m.local_id, m.body.chars().take(160).collect::<String>());
            }
            if m.raw_type >> 32 == 57 && b.contains(".zip") {
                println!("QUOTE-FILE group={} lid={} body={}", g.name, m.local_id, m.body.chars().take(160).collect::<String>());
            }
        }
    }
    println!("total={total} leaks={leaks} unparsed={unparsed}");
}
