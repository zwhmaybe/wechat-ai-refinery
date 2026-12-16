use std::collections::BTreeMap;
fn main() {
    let dec = app_lib::diag::current_dec_dir().to_string_lossy().to_string();
    let groups = app_lib::db::list_sessions(std::path::Path::new(&dec)).unwrap();
    let mut stat: BTreeMap<i64, (usize, String, String)> = BTreeMap::new();
    for g in groups.iter().take(200) {
        if let Ok(msgs) = app_lib::db::dump_group(std::path::Path::new(&dec), &g.id) {
            for m in msgs {
                let e = stat.entry(m.raw_type).or_insert((0, m.kind.clone(), m.body.chars().take(60).collect()));
                e.0 += 1;
            }
        }
    }
    println!("{:<24} {:>8}  {:<12} sample", "raw_type", "count", "kind");
    for (k, (n, kind, sample)) in stat {
        println!("{:<24} {:>8}  {:<12} {}", format!("{} (0x{:x})", k, k), n, kind, sample.replace('\n', " "));
    }
}
