// 测试「重新生成」：对已完成订单重新清洗并回到待确认
fn main() {
    let dec = app_lib::diag::current_dec_dir();
    let db = app_lib::diag::current_db_storage().to_string();
    let orders = app_lib::orders::list_orders(Some(app_lib::diag::current_account_name()), None, Some(app_lib::diag::arg_or("kw", "").into()), None, None).unwrap();
    if orders.is_empty() { println!("no order"); return; }
    let o = &orders[0];
    println!("before: id={} status={} items={}", o.id, o.status, o.items.len());
    let r = tauri::async_runtime::block_on(app_lib::orders::regenerate_order_impl(
        None,
        o.id.clone(), dec.to_string_lossy().to_string(), Some(db), None));
    match r {
        Ok(n) => {
            println!("after: status={} customer={} items={} note_len={}", n.status, n.customer_name, n.items.len(), n.note.chars().count());
            println!("item0 source: {}", n.items.first().map(|i| i.source.clone()).unwrap_or_default());
            println!("evidence: {}", n.evidence.chars().take(600).collect::<String>());
        }
        Err(e) => println!("ERR: {e}"),
    }
}
