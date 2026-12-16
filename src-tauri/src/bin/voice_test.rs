use std::path::Path;
fn main() {
    let dec = app_lib::diag::current_dec_dir().to_string_lossy().to_string();
    let con =
        rusqlite::Connection::open(Path::new(&dec).join("message").join("media_0.db")).unwrap();
    let names: Vec<String> = con
        .prepare("SELECT user_name FROM Name2Id")
        .unwrap()
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .filter_map(|x| x.ok())
        .collect();
    println!("Name2Id: {:?}", names);
    for (i, n) in names.iter().enumerate() {
        let cid = (i + 1) as i64;
        let row: rusqlite::Result<(i64, i64)> = con.query_row(
            "SELECT local_id, length(voice_data) FROM VoiceInfo WHERE chat_name_id = ?1 LIMIT 1",
            [cid],
            |r| Ok((r.get(0)?, r.get(1)?)),
        );
        if let Ok((lid, dlen)) = row {
            println!("chat={n} id={cid} local_id={lid} len={dlen}");
            if let Some(d) = app_lib::media::find_voice_data(Path::new(&dec), n, lid) {
                println!(
                    "  extracted {}B head={}",
                    d.len(),
                    hex::encode(&d[..8.min(d.len())])
                );
                let cache = Path::new(r"D:\Code\_wx\voice_out");
                let p = app_lib::media::export_voice(&d, cache, "test");
                println!("  exported: {:?}", p);
            }
        }
    }
}
