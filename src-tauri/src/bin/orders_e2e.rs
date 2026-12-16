// 订单后端全流程自测：插入 → 列表 → 确认 → 提醒 → 导出 → 删除
use app_lib::orders;

fn main() {
    let _ = orders::list_orders(None, None, None, None, None);
    let db = orders::db_path();
    let c = rusqlite::Connection::open(&db).expect("open");
    let now = chrono::Utc::now().timestamp();
    c.execute(
        "INSERT OR REPLACE INTO orders(id,account,session_id,session_name,customer_name,phone,address,items,total_amount,delivery,note,source_msg_ids,source_time,status,confidence,ai_reason,created_at,updated_at) VALUES (?1,'testacc','sess1','测试客户','张三','13800138000','北京市朝阳区',?2,199.5,'明后天','','[1,2]',?3,'pending_confirm',0.88,'测试',?3,?3)",
        rusqlite::params!["ORDTEST001", r#"[{"name":"苹果","spec":"5斤装","qty":2,"price":99.75}]"#, now],
    ).unwrap();
    let list = orders::list_orders(Some("testacc".into()), None, None, None, None).unwrap();
    println!("list={} first_status={}", list.len(), list[0].status);
    let o = orders::confirm_order("ORDTEST001".into(), None).unwrap();
    println!("confirmed status={} confirmed_at={:?}", o.status, o.confirmed_at.is_some());
    let rem = orders::list_reminders(Some("testacc".into())).unwrap();
    println!("reminders={}", rem.len());
    let p = orders::export_orders_csv(Some("testacc".into()), None, None, None).unwrap();
    println!("csv={p}");
    if let Ok(s) = std::fs::read_to_string(&p) {
        for line in s.lines().take(3) {
            println!("  {}", line);
        }
    }
    orders::delete_order("ORDTEST001".into()).unwrap();
    let c = rusqlite::Connection::open(&db).unwrap();
    let _ = c.execute("DELETE FROM customers WHERE account='testacc'", []);
    let _ = c.execute("DELETE FROM analysis_cursor WHERE account='testacc'", []);
    let _ = std::fs::remove_file(&p);
    println!("ok");
    manual_create_check();
}

#[allow(dead_code)]
fn manual_create_check() {
    let mut patch = app_lib::orders::OrderPatch::default();
    patch.customer_name = Some("李四".into());
    patch.total_amount = Some(7.5);
    patch.items = Some(vec![app_lib::orders::OrderItem { name: "香蕉".into(), spec: "".into(), qty: 3.0, price: Some(2.5), source: String::new() }]);
    let created = app_lib::orders::create_order(
        r"D:\test\xwechat_files\TESTACC\db_storage".into(),
        "manual_sess".into(),
        "手动客户".into(),
        patch,
    ).expect("create_order");
    println!("manual created id={} no={:?} source={} status={} total={:?}", created.id, created.order_no, created.source, created.status, created.total_amount);
    let stats = app_lib::orders::order_stats(Some("TESTACC".into())).expect("stats");
    println!("stats today={} amount={}", stats.today_count, stats.today_amount);
    app_lib::orders::delete_order(created.id.clone()).unwrap();
    let c = rusqlite::Connection::open(app_lib::orders::db_path()).unwrap();
    let _ = c.execute("DELETE FROM customers WHERE account='TESTACC'", []);
}
