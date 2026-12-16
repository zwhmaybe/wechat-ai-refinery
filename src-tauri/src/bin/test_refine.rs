// 测试「提炼选中」refine_order_messages：应带附件正文输出订单明细 JSON
fn main() {
    let dec = app_lib::diag::current_dec_dir();
    let db = app_lib::diag::current_db_storage().to_string();
    let orders = app_lib::orders::list_orders(Some(app_lib::diag::current_account_name()), None, Some(app_lib::diag::arg_or("kw", "").into()), None, None).unwrap();
    if orders.is_empty() { println!("no order"); return; }
    let o = &orders[0];
    println!("order {} {} msgs={}", o.id, o.session_name, o.source_msg_ids.len());
    let r = tauri::async_runtime::block_on(app_lib::orders::refine_order_messages_impl(
        None,
        o.id.clone(),
        dec.to_string_lossy().to_string(),
        Some(db),
        o.source_msg_ids.clone(),
        None,
    ));
    match r {
        Ok(t) => println!("--- RESULT ---\n{}", t.chars().take(1400).collect::<String>()),
        Err(e) => println!("ERR: {e}"),
    }
}
