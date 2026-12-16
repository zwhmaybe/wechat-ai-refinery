use std::collections::HashMap;
fn main() {
    let dec = app_lib::diag::current_dec_dir();
    let sessions = app_lib::db::list_sessions(&dec).expect("list_sessions");
    let mut stat: HashMap<String, usize> = HashMap::new();
    let mut unknown: Vec<(String,String)> = Vec::new();
    for s in &sessions {
        let msgs = match app_lib::db::dump_group(&dec, &s.id) { Ok(m) => m, Err(_) => continue };
        for m in &msgs {
            *stat.entry(m.kind.clone()).or_insert(0) += 1;
            if m.kind == "未识别" && unknown.len() < 10 {
                unknown.push((format!("《{}》[{}] {}", s.name, m.time, m.sender), m.body.chars().take(160).collect()));
            }
        }
    }
    let mut v: Vec<_> = stat.into_iter().collect();
    v.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    for (k, n) in v { println!("{k}: {n}"); }
    println!("\n--- 未识别样本 ---");
    for (h, b) in unknown { println!("{h}\n  {b}\n"); }
}
