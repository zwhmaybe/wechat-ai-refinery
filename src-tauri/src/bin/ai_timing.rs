use std::time::Instant;
fn main() {
    let cfg = app_lib::config::load();
    let p = cfg.providers.first().unwrap().clone();
    let rt = tokio::runtime::Runtime::new().unwrap();
    // 模拟订单精简 prompt：约 1500 字 + 1 图
    let user = format!("客户会话：示例客户\n【消息时间线】\n{}\n\n【任务】只输出 JSON：{{\"is_order\":true,\"order\":{{\"customer_name\":\"\",\"items\":[{{\"name\":\"\",\"spec\":\"\",\"qty\":0,\"price\":null,\"source\":\"\"}}]}}}}", "x".repeat(1500));
    let t = Instant::now();
    let r = rt.block_on(app_lib::ai::chat(&p, "只输出JSON。", &user));
    println!("纯文本 prompt≈1600字: {:?} -> {:?}", t.elapsed(), r.map(|s| s.chars().count()).map_err(|e| e.to_string()));
    // 长 prompt ≈ 15000 字
    let user2 = format!("客户会话：示例客户\n【消息时间线】\n{}\n\n【任务】只输出 JSON：{{\"is_order\":true}}", "x".repeat(15000));
    let t2 = Instant::now();
    let r2 = rt.block_on(app_lib::ai::chat(&p, "只输出JSON。", &user2));
    println!("长文本 prompt≈15000字: {:?} -> {:?}", t2.elapsed(), r2.map(|s| s.chars().count()).map_err(|e| e.to_string()));
}
