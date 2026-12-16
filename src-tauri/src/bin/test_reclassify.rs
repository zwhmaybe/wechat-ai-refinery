// 用新「订单判定」规则对所有待确认草稿重新分析：真订单留待确认，其余进已过滤(rejected)
fn main() {
    let dec = app_lib::diag::current_dec_dir();
    let db = app_lib::diag::current_db_storage().to_string();
    let orders = app_lib::orders::list_orders(Some(app_lib::diag::current_account_name()), None, None, None, None).unwrap();
    let pending: Vec<_> = orders.iter().filter(|o| o.status == "pending_confirm").collect();
    println!("pending: {}", pending.len());
    for o in pending {
        let r = tauri::async_runtime::block_on(app_lib::orders::regenerate_order_impl(
        None,
            o.id.clone(), dec.to_string_lossy().to_string(), Some(db.clone()), None));
        match r {
            Ok(n) => println!("{}  ->  {}  ({}…)", n.session_name, n.status, n.ai_reason.chars().take(60).collect::<String>()),
            Err(e) => println!("{}  ERR  {}", o.session_name, e),
        }
    }
}
