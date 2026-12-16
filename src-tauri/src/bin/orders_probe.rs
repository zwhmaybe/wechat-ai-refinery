// 订单清洗诊断：对指定会话跑一次 analyze_session_order，打印 AI 原始返回
fn main() {
    let dec = app_lib::diag::current_dec_dir();
    let db = app_lib::diag::current_db_storage().to_string();
    let sessions = app_lib::db::list_sessions(&dec).expect("list_sessions");
    let key = app_lib::diag::arg_or("kw", "");
    let s = sessions.iter().find(|s| s.name.contains(&key)).expect("session not found");
    println!("session: {} ({})", s.name, s.id);
    let r = tauri::async_runtime::block_on(app_lib::orders::analyze_session_order(
        db,
        dec.to_string_lossy().to_string(),
        s.id.clone(),
        s.name.clone(),
        None,
        None,
    ));
    match r {
        Ok(res) => {
            println!("is_order={} reason=[{}] order_some={} analyzed={}", res.is_order, res.reason, res.order.is_some(), res.analyzed);
            let raw: String = res.raw.chars().take(1200).collect();
            println!("--- RAW ---\n{}\n-----------", raw);
        }
        Err(e) => println!("ERR: {e}"),
    }
}
