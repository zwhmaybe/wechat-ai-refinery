// 验证：一次分析一个版本（重新生成 -> v+1，旧版留快照）
fn main() {
    let dec = app_lib::diag::current_dec_dir();
    let db = app_lib::diag::current_db_storage().to_string();
    let orders = app_lib::orders::list_orders(Some(app_lib::diag::current_account_name()), None, Some(app_lib::diag::arg_or("kw", "").into()), None, None).unwrap();
    if orders.is_empty() { println!("no order"); return; }
    let o = &orders[0];
    println!("before: version={} status={} items={}", o.version, o.status, o.items.len());
    let r = tauri::async_runtime::block_on(app_lib::orders::regenerate_order_impl(
        None,
        o.id.clone(), dec.to_string_lossy().to_string(), Some(db), None));
    match r {
        Ok(n) => println!("after: version={} status={} items={}", n.version, n.status, n.items.len()),
        Err(e) => println!("ERR {e}"),
    }
    let vers = app_lib::orders::order_versions(o.id.clone()).unwrap();
    println!("versions={}", vers.len());
    for v in &vers {
        let d: String = v.data.chars().take(150).collect();
        println!("v{} current={} status={} data={}", v.version, v.is_current, v.status, d);
    }
}
